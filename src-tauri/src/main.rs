#![windows_subsystem = "windows"]

fn main() {
    if magpie_hud_lib::raise_existing_instance() {
        return;
    }
    magpie_hud_lib::run();
}
