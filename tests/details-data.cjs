'use strict';
const assert = require('node:assert/strict');
const { aggregate, group, filter, requestPage, cycleEstimate, cycleVisible } = require('../ui/details-data.js');
const rows = [
  { id:'a', session:'s', sourceKey:'one', model:'A', provider:'p', account:'u', timestamp:1000, input:100, output:100, cacheRead:900, tokens:1100, generationMs:1000, outcome:'success' },
  { id:'b', session:'s', sourceKey:'two', model:'B', provider:'p', account:'u', timestamp:2000, input:900, output:900, cacheRead:100, tokens:1900, generationMs:9000, outcome:'success' },
  { id:'c', session:'t', sourceKey:'one', model:'A', provider:'p', account:'u', timestamp:3000, input:0, output:99, cacheRead:0, tokens:99, generationMs:null, outcome:'cancelled' },
];
const costs = [{ rowIds:['a'], cost:1, priced:1, unpriced:0 },{ rowIds:['b'], cost:2, priced:1, unpriced:0 }];
const all = aggregate(rows,costs);
assert.equal(all.tokens,3099);assert.equal(all.speed,100);assert.equal(all.cache,50);
assert.equal(all.cost,3);assert.equal(all.average,1.5);assert.equal(all.priced,2);assert.equal(all.cancelled,1);
const onlyA = filter(rows,{model:new Set(['A'])});
assert.equal(aggregate(onlyA,costs).cost,1,'model subset uses its own request price');
assert.equal(aggregate(filter(rows,{model:new Set(['B']),sourceKey:new Set(['two'])},'s'),costs).cost,2);
assert.equal(aggregate(filter(rows,{},'',{provider:'p',account:'u',start:1000,end:2000}),costs).cost,1);
assert.equal(group(rows,r=>r.model,costs).reduce((n,g)=>n+(g.stats.cost??0),0),all.cost);
assert.equal(aggregate([rows[2]],costs).cost,null,'unmatched remains unknown');
assert.equal(aggregate([rows[2]],[{rowIds:['c'],cost:0,priced:1}]).cost,0,'real zero cost is preserved');
assert.equal(group(rows,r=>r.model,costs).reduce((n,g)=>n+g.stats.tokens,0),all.tokens);
assert.deepEqual(filter(rows,{},'',{provider:'p',account:'u',start:1000,end:2000}).map(r=>r.id),['a'],'cycle uses half-open boundaries');
assert.equal(filter(rows,{sourceKey:new Set(['one'])},'s').length,1);
assert.equal(aggregate([],costs).cost,0);assert.equal(aggregate([],costs).speed,null);assert.equal(aggregate([],costs).cache,null);
assert.equal(aggregate([rows[2]],costs).speed,null,'cancelled request excluded from TPS');
const agy = {provider:'antigravity',account:'Antigravity 本机',start:1000,end:3000,localSource:true,modelPool:'gemini'};
const codex = {provider:'codex',account:'ChatGPT (本机)',start:1000,end:3000,localSource:true};
const gateway = {provider:'codex',account:'example@example.com',start:1000,end:3000};
const localRow = (id,provider,account,model,timestamp=1000) => ({
  ...rows[0],id,provider,account,model,timestamp,localSource:true,accountKey:JSON.stringify([provider,account])
});
const clients = [
  localRow('a','antigravity','Antigravity Desktop','Gemini-4'),
  localRow('b','antigravity','Antigravity CLI','Orchestrator',2999),
  localRow('c','antigravity','Antigravity CLI','Gemini-4',3000),
  localRow('d','antigravity','Antigravity Desktop','Gemini-4',999),
  ...['CLAUDE-sonnet','gPt-6','O1-mini','o3','O4','Codex'].map((model,i)=>
    localRow(model,'antigravity',i%2?'Antigravity CLI':'Antigravity Desktop',model)),
  localRow('chat','codex','ChatGPT','gpt'),
  localRow('cli','codex','Codex CLI','gpt'),
  {...localRow('gw','codex',gateway.account,'gpt'),localSource:false},
];
const gemini = filter(clients,{},'',agy);
assert.deepEqual(gemini.map(r=>r.id),['a','b']);
const thirdParty = filter(clients,{},'',{...agy,modelPool:'claude-gpt'});
assert.deepEqual(thirdParty.map(r=>r.id),['CLAUDE-sonnet','gPt-6','O1-mini','o3','O4','Codex']);
assert.deepEqual(filter(clients,{},'',codex).map(r=>r.id),['chat','cli']);
assert.deepEqual(filter(clients,{},'',gateway).map(r=>r.id),['gw']);
assert.deepEqual(filter(clients,{},'',{...gateway,account:'ChatGPT'}),[]);
assert.deepEqual(filter(clients,{},'',{...agy,modelPool:'unknown'}),[]);
const visible = (cycle,provider,account) => cycleVisible(cycle,{
  provider:new Set([provider]),accountKey:new Set(account?[JSON.stringify([provider,account])]:[])
});
assert.ok(visible(agy,'antigravity') && visible(agy,'antigravity','Antigravity Desktop'));
for (const account of ['ChatGPT','Codex Desktop','Codex CLI']) assert.ok(visible(codex,'codex',account));
assert.ok(!visible(codex,'codex',gateway.account) && !visible(agy,'codex') && visible(gateway,'codex',gateway.account));
const cliOnly = filter(clients,{accountKey:new Set([gemini[1].accountKey])},'',agy);
assert.equal(aggregate(cliOnly,costs).cost,2);
const actual = aggregate(gemini,costs);
assert.equal(actual.cost,3);
assert.deepEqual(cycleEstimate(75,actual),{used:25,estimate:12});
for (const remaining of [null,100,99.5]) assert.equal(cycleEstimate(remaining,actual).estimate,null);
assert.equal(cycleEstimate(10,aggregate(thirdParty,costs)).estimate,null);
assert.equal(cycleEstimate(50,aggregate([],costs)).estimate,0);

const many=Array.from({length:75},(_,i)=>({...rows[0],id:'row-'+i,timestamp:i,tokens:i}));
const paged=requestPage(many,[],{sort:'value',metric:'tokens',page:1,pageSize:30,descending:true});
assert.equal(paged.rows.length,30);assert.equal(paged.rows[0].tokens,44);assert.equal(paged.rows.at(-1).tokens,15);
assert.equal(paged.total,75,'pagination retains total matching rows');
assert.equal(requestPage(many,[],{sort:'time',page:99}).page,2,'out-of-range page clamps');
const prices=[{rowIds:['row-1'],cost:0,priced:1},{rowIds:['row-2'],cost:2,priced:1}];
assert.deepEqual(requestPage(many,prices,{sort:'value',metric:'cost',descending:false}).rows.slice(0,2).map(r=>r.id),['row-1','row-2']);
assert.deepEqual(requestPage(many,prices,{sort:'value',metric:'cost',descending:true}).rows.slice(0,2).map(r=>r.id),['row-2','row-1']);
assert.equal(requestPage([],[],{}).page,0);
console.log('Detail aggregation and request paging: weighted metrics, exact costs, global sorting, page bounds, filters and cycles passed.');
