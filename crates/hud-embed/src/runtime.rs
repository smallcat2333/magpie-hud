use crate::config::EmbedConfig;
use hud_core::{
    paths,
    service::{PowerMode, Service},
    usage::{RouteSnapshot, UsageLedger},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    time::Duration,
};

pub const EVENT_ROUTE_UPDATE: &str = "magpie-hud:route-update";
pub const EVENT_VISIBILITY: &str = "magpie-hud:visibility";

pub type EmitFn = Arc<dyn Fn(&str, Value) + Send + Sync + 'static>;

struct Inner {
    config: EmbedConfig,
    config_error: Option<String>,
    timezone: String,
    snapshot: Arc<RouteSnapshot>,
    last_emitted_snapshot: Option<Arc<RouteSnapshot>>,
    pending_route_emit: bool,
    service: Option<Arc<Service>>,
    stop: Arc<AtomicBool>,
    visible_flag: Arc<AtomicBool>,
    wake: Arc<(Mutex<u64>, Condvar)>,
    generation: u64,
    /// `consumer_id -> visible`
    consumers: HashMap<String, bool>,
}

/// 面向宿主应用的嵌入式 Magpie HUD 运行时：
/// - 默认未启动任何后台线程（懒启动）；
/// - 首个消费者 `acquire` 时启动 `hud_core::Service`；
/// - 所有消费者都不可见时自动切入 `PowerMode::Background` 并静默推送；
/// - 最后一个消费者 `release` 或宿主退出时立即停止 `Service` 释放资源。
pub struct EmbedRuntime {
    inner: Arc<Mutex<Inner>>,
    emit: EmitFn,
}

impl EmbedRuntime {
    pub fn new(emit: EmitFn) -> Arc<Self> {
        let (config, config_error) = EmbedConfig::load_default();
        let snapshot = Arc::new(empty_snapshot(&config, config_error.clone()));
        Arc::new(Self {
            inner: Arc::new(Mutex::new(Inner {
                config,
                config_error,
                timezone: paths::local_timezone(),
                snapshot,
                last_emitted_snapshot: None,
                pending_route_emit: false,
                service: None,
                stop: Arc::new(AtomicBool::new(true)),
                visible_flag: Arc::new(AtomicBool::new(false)),
                wake: Arc::new((Mutex::new(0), Condvar::new())),
                generation: 0,
                consumers: HashMap::new(),
            })),
            emit,
        })
    }

    /// 登记消费者；若采集服务尚未运行则立即懒启动。
    pub fn acquire(self: &Arc<Self>, consumer_id: String, visible: bool) -> Value {
        let mut start_args = None;
        let mut power_update = None;
        let mut wake = None;
        let mut flush_emit = None;

        {
            let mut inner = self.lock();
            inner.consumers.insert(consumer_id, visible);
            let any_visible = inner.consumers.values().any(|&v| v);
            let prev_visible = inner.visible_flag.swap(any_visible, Ordering::AcqRel);

            if inner.service.is_none() {
                let (config, config_error) = EmbedConfig::load_default();
                inner.config = config;
                inner.config_error = config_error;
                inner.timezone = paths::local_timezone();
                inner.generation = inner.generation.wrapping_add(1);
                inner.last_emitted_snapshot = None;
                inner.pending_route_emit = false;
                inner.stop = Arc::new(AtomicBool::new(false));
                inner.snapshot = Arc::new(empty_snapshot(&inner.config, inner.config_error.clone()));
                start_args = Some((
                    inner.config.clone(),
                    inner.generation,
                    inner.stop.clone(),
                    inner.visible_flag.clone(),
                    inner.wake.clone(),
                    any_visible,
                ));
            } else {
                if prev_visible != any_visible {
                    wake = Some(inner.wake.clone());
                    power_update = inner.service.clone().map(|s| (s, any_visible));
                    if any_visible && inner.pending_route_emit {
                        flush_emit = prepare_route_emit(&mut inner, any_visible);
                    }
                }
            }
        }

        if let Some((config, generation, stop, visible_flag, wake, any_visible)) = start_args {
            self.spawn_collector(config, generation, stop, visible_flag, wake, any_visible);
        }
        if let Some(wake) = wake {
            notify_wake(&wake);
        }
        if let Some((service, any_visible)) = power_update {
            service.set_power_mode(if any_visible {
                PowerMode::Active
            } else {
                PowerMode::Background
            });
        }
        if let Some((snapshot, omit_heavy)) = flush_emit {
            (self.emit)(
                EVENT_ROUTE_UPDATE,
                route_update_payload(&snapshot, omit_heavy),
            );
        }

        self.startup_state()
    }

    /// 更新指定消费者的可见性，联动采集服务功耗档位与推送静默。
    pub fn set_visibility(&self, consumer_id: &str, visible: bool) {
        let (changed, any_visible, service, wake, flush_emit) = {
            let mut inner = self.lock();
            if let Some(slot) = inner.consumers.get_mut(consumer_id) {
                if *slot == visible {
                    return;
                }
                *slot = visible;
            } else {
                return;
            }
            let any_visible = inner.consumers.values().any(|&v| v);
            let prev_visible = inner.visible_flag.swap(any_visible, Ordering::AcqRel);
            let changed = prev_visible != any_visible;
            let flush_emit = if changed && any_visible && inner.pending_route_emit {
                prepare_route_emit(&mut inner, true)
            } else {
                None
            };
            (
                changed,
                any_visible,
                inner.service.clone(),
                inner.wake.clone(),
                flush_emit,
            )
        };

        if changed {
            notify_wake(&wake);
            if let Some(service) = service {
                service.set_power_mode(if any_visible {
                    PowerMode::Active
                } else {
                    PowerMode::Background
                });
            }
            (self.emit)(EVENT_VISIBILITY, json!({ "visible": any_visible }));
        }
        if let Some((snapshot, omit_heavy)) = flush_emit {
            (self.emit)(
                EVENT_ROUTE_UPDATE,
                route_update_payload(&snapshot, omit_heavy),
            );
        }
    }

    /// 注销消费者；若已无活跃消费者则立即停止采集服务并释放资源。
    pub fn release(&self, consumer_id: &str) {
        let (service_to_stop, power_update, wake) = {
            let mut inner = self.lock();
            inner.consumers.remove(consumer_id);
            if inner.consumers.is_empty() {
                inner.stop.store(true, Ordering::Release);
                inner.visible_flag.store(false, Ordering::Release);
                inner.generation = inner.generation.wrapping_add(1);
                inner.last_emitted_snapshot = None;
                inner.pending_route_emit = false;
                let service = inner.service.take();
                (service, None, Some(inner.wake.clone()))
            } else {
                let any_visible = inner.consumers.values().any(|&v| v);
                let prev_visible = inner.visible_flag.swap(any_visible, Ordering::AcqRel);
                let power_update = if prev_visible != any_visible {
                    inner.service.clone().map(|s| (s, any_visible))
                } else {
                    None
                };
                let wake = if prev_visible != any_visible {
                    Some(inner.wake.clone())
                } else {
                    None
                };
                (None, power_update, wake)
            }
        };

        if let Some(wake) = wake {
            notify_wake(&wake);
        }
        if let Some((service, any_visible)) = power_update {
            service.set_power_mode(if any_visible {
                PowerMode::Active
            } else {
                PowerMode::Background
            });
        }
        if let Some(service) = service_to_stop {
            std::thread::spawn(move || service.stop());
        }
    }

    /// 宿主退出时强制停止采集服务。
    pub fn stop_all(&self) {
        let (service, wake) = {
            let mut inner = self.lock();
            inner.consumers.clear();
            inner.stop.store(true, Ordering::Release);
            inner.visible_flag.store(false, Ordering::Release);
            inner.generation = inner.generation.wrapping_add(1);
            (inner.service.take(), inner.wake.clone())
        };
        notify_wake(&wake);
        if let Some(service) = service {
            service.stop();
        }
    }

    pub fn active_consumers(&self) -> usize {
        self.lock().consumers.len()
    }

    /// 返回当前启动快照（与 `magpie-hud` 桌面端 `startup_state` 结构兼容）。
    pub fn startup_state(&self) -> Value {
        let inner = self.lock();
        let visible = inner.visible_flag.load(Ordering::Acquire);
        json!({
            "snapshot": &*inner.snapshot,
            "pinned": false,
            "visible": visible,
            "timezone": inner.timezone,
            "serverNow": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "embed": true,
        })
    }

    /// 执行只读数据查询（同步阻塞，调用方应在工作线程或 `spawn_blocking` 中调用）。
    pub fn query(&self, command: &str, args: Value) -> Result<Value, String> {
        let mapped = match command {
            "query_usage_details" => "query_usage_details_overview",
            other => other,
        };
        let service = self.lock().service.clone();
        let Some(service) = service else {
            return Err("Magpie HUD 采集尚未就绪，请稍后重试".into());
        };
        service.query(mapped, args)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn spawn_collector(
        self: &Arc<Self>,
        config: EmbedConfig,
        generation: u64,
        stop: Arc<AtomicBool>,
        visible_flag: Arc<AtomicBool>,
        wake: Arc<(Mutex<u64>, Condvar)>,
        initial_visible: bool,
    ) {
        let runtime = Arc::clone(self);
        std::thread::spawn(move || {
            let service = Service::start(config.to_service_config());
            {
                let mut inner = runtime.lock();
                if inner.generation != generation || stop.load(Ordering::Acquire) {
                    drop(inner);
                    service.stop();
                    return;
                }
                inner.service = Some(service.clone());
            }
            service.set_power_mode(if initial_visible {
                PowerMode::Active
            } else {
                PowerMode::Background
            });

            let mut previous_rev = None;
            while !stop.load(Ordering::Acquire) {
                if !visible_flag.load(Ordering::Acquire)
                    && !wait_visible_or_stop(&wake, &stop, &visible_flag)
                {
                    break;
                }
                if let Some(current) =
                    service.wait_snapshot_if_changed(previous_rev, Duration::from_millis(500))
                {
                    previous_rev = Some(current.revision);
                    let mut snapshot = (*current).clone();
                    let route_emit = {
                        let mut inner = runtime.lock();
                        if inner.generation != generation {
                            break;
                        }
                        snapshot.revision = inner.snapshot.revision + 1;
                        if inner.config_error.is_some() {
                            snapshot.error = inner.config_error.clone();
                        }
                        inner.snapshot = Arc::new(snapshot);
                        let visible = inner.visible_flag.load(Ordering::Acquire);
                        prepare_route_emit(&mut inner, visible)
                    };
                    if let Some((snapshot, omit_heavy)) = route_emit {
                        (runtime.emit)(
                            EVENT_ROUTE_UPDATE,
                            route_update_payload(&snapshot, omit_heavy),
                        );
                    }
                }
            }
            service.stop();
        });
    }
}

fn empty_snapshot(config: &EmbedConfig, error: Option<String>) -> RouteSnapshot {
    UsageLedger::new(chrono::Local::now().date_naive()).snapshot(&config.magpie_host, "waiting", error)
}

fn heavy_ledger_unchanged(prev: &RouteSnapshot, cur: &RouteSnapshot) -> bool {
    prev.date == cur.date
        && prev.ledger_revision == cur.ledger_revision
        && prev.model_usage == cur.model_usage
        && prev.recent_requests == cur.recent_requests
        && prev.caller_key_names == cur.caller_key_names
        && prev.model_prices == cur.model_prices
}

fn route_update_payload(snapshot: &RouteSnapshot, omit_heavy_ledger: bool) -> Value {
    let mut value = serde_json::to_value(snapshot).unwrap_or(Value::Null);
    if omit_heavy_ledger {
        if let Some(obj) = value.as_object_mut() {
            obj.remove("modelUsage");
            obj.remove("recentRequests");
            obj.remove("callerKeyNames");
            obj.remove("modelPrices");
            obj.insert("ledgerUnchanged".into(), Value::Bool(true));
        }
    }
    value
}

fn prepare_route_emit(inner: &mut Inner, visible: bool) -> Option<(Arc<RouteSnapshot>, bool)> {
    if !visible {
        inner.pending_route_emit = true;
        return None;
    }
    inner.pending_route_emit = false;
    let current = Arc::clone(&inner.snapshot);
    let omit_heavy = inner
        .last_emitted_snapshot
        .as_deref()
        .is_some_and(|prev| heavy_ledger_unchanged(prev, &current));
    inner.last_emitted_snapshot = Some(Arc::clone(&current));
    Some((current, omit_heavy))
}

fn notify_wake(wake: &(Mutex<u64>, Condvar)) {
    let mut seq = wake.0.lock().unwrap_or_else(|e| e.into_inner());
    *seq = seq.wrapping_add(1);
    wake.1.notify_all();
}

fn wait_visible_or_stop(
    wake: &(Mutex<u64>, Condvar),
    stop: &AtomicBool,
    visible: &AtomicBool,
) -> bool {
    let mut seq = wake.0.lock().unwrap_or_else(|e| e.into_inner());
    while !stop.load(Ordering::Acquire) && !visible.load(Ordering::Acquire) {
        seq = wake.1.wait(seq).unwrap_or_else(|e| e.into_inner());
    }
    !stop.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_update_payload_omits_heavy_fields_when_unchanged() {
        let mut snap = RouteSnapshot {
            revision: 1,
            ledger_revision: 5,
            date: "2026-12-12".into(),
            ..Default::default()
        };
        snap.caller_key_names.insert("k".into(), "demo".into());

        let full = route_update_payload(&snap, false);
        assert!(full.get("ledgerUnchanged").is_none());
        assert_eq!(full["callerKeyNames"]["k"], "demo");

        let delta = route_update_payload(&snap, true);
        assert_eq!(delta["ledgerUnchanged"], Value::Bool(true));
        assert!(delta.get("callerKeyNames").is_none());
    }

    #[test]
    fn runtime_starts_lazily_and_tracks_consumers() {
        let rt = EmbedRuntime::new(Arc::new(|_, _| {}));
        assert_eq!(rt.active_consumers(), 0);
        let state = rt.startup_state();
        assert_eq!(state["embed"], Value::Bool(true));
        assert!(rt.query("query_date_stats", json!({"date": "2026-12-12"})).is_err());
    }
}
