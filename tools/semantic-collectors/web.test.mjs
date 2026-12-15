import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, writeFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { exportBuild, engines, collectBuild } from "./web.mjs";
import { collect as collectCalls } from "./javascript.mjs";

const engine = engines(process.env.RIFT_WEB_ENGINES);
const fileIdentity = version => ({ Released: { release: "fixture", version, path: "entry.ts" } });
async function fixture(files, selections, build = "light", revision = 1) {
  const root = await mkdtemp(join(tmpdir(), "rift-web-"));
  const sources = [];
  const selected = {};
  for (const [filename, text] of Object.entries(files)) {
    await writeFile(join(root, filename), text);
    const unit = `rift://source?namespace=local&path=${filename}`;
    sources.push({ unit, filename, path: filename, selected: Boolean(selections[filename]) && selections[filename].selected !== false });
    if (selections[filename]) selected[unit] = selections[filename];
  }
  const manifest = { producer: "web.compiler", revision: 1, context: { build }, category: "references", sources };
  const exported = await exportBuild(engine, manifest, { id: build, revision, producer_revision: "1", files: selected }, root);
  return { root, exported, sources };
}

for (const language of ["vue", "svelte"]) test(`${language} compiler selects instance calls and generated scopes with original UTF-8 ranges`, async () => {
  const script = language === "vue" ? "<script>export function run(){return 2}</script><script setup>function run(){return 1}</script><template><button @click=\"run()\">灯</button></template>" : "<script module>export function run(){return 2}</script><script>function run(){return 1}</script><button onclick={run}>灯</button>";
  const name = `Panel.${language}`;
  const f = await fixture({ [name]: script }, { [name]: { language, scope: "panel" } });
  try {
    const selected = f.sources[0].bindings;
    assert.equal(selected.provider, "engine");
    const reference = f.exported.records[f.sources[0].unit].observations.find(row => row.occurrence.start > Buffer.byteLength(script.slice(0, script.indexOf("<button"))));
    assert.ok(reference);
    const target = selected.declarations.find(entry => entry.range.start === reference.target.range.start).target;
    assert.equal(target.candidate.member, "<instance>/run");
    assert.equal(target.source, `rift://source?namespace=local&path=${name}#${script.indexOf("function run", script.indexOf("</script>") + 9)}-${script.indexOf("</script>", script.indexOf("</script>") + 9)}`);
    assert.ok(selected.owners.find(owner => owner.source.includes("&key=")).source.includes("&key="));
    assert.ok(selected.owners.some(owner => owner.member === "run"));
  } finally { await rm(f.root, { recursive: true }); }
});

test("CSS compiler retains escaped selector identity, module exports, property uses and scoped imports", async () => {
  const text = "@import './base.css'; .\\63 ard, .other:hover {--color:red;color:var(--color)}";
  const f = await fixture({ "style.css": text, "base.css": ".base{color:red}" }, { "style.css": { language: "css", scope: "panel", modules: true, modulesOptions: { generateScopedName: "[name]__[local]" } } });
  try {
    const declarations = f.sources[0].bindings.declarations;
    assert.ok(declarations.some(entry => entry.target.symbol.endsWith("#.card") && entry.target.candidate.binding["css.exports"].includes('"card":')));
    const records = f.exported.records[f.sources[0].unit].observations;
    assert.ok(records.some(row => row.category === "imports" && row.target.unit.endsWith("base.css")));
    const property = records.find(row => row.category === "references");
    assert.equal(Buffer.from(text).subarray(property.occurrence.start, property.occurrence.end).toString(), "--color");
    assert.equal(declarations.find(entry => entry.range.start === property.target.range.start).target.candidate.member, "--color");
  } finally { await rm(f.root, { recursive: true }); }
});

test("real Tailwind builds select the same TSX utility and variant occurrence independently", async () => {
  const targets = [];
  for (const build of ["light", "dark"]) {
    const text = "export const Panel = <p className=\"picked:beacon nonexistent:beacon\"/>;";
    const f = await fixture({ "Panel.tsx": text, "theme.css": `@utility beacon { color: ${build === "light" ? "red" : "blue"}; } @custom-variant picked (&:hover);` }, { "Panel.tsx": { language: "typescript", tailwind: "rift://source?namespace=local&path=theme.css" } }, build);
    try {
      const entries = f.sources[0].bindings.declarations;
      assert.deepEqual(entries.map(entry => entry.target.candidate.member), ["picked", "beacon"]);
      assert.deepEqual(entries.map(entry => Buffer.from(text).subarray(entry.range.start, entry.range.end).toString()), ["picked", "beacon"]);
      assert.equal(entries[1].target.symbol, "rift://symbol/tailwind/theme#beacon");
      targets.push(entries[1].target.candidate);
      const manifest = join(f.root, "manifest.json"), facts = join(f.root, "facts.json");
      await writeFile(manifest, JSON.stringify(f.exported.manifest)); await writeFile(facts, JSON.stringify(f.exported));
      const output = spawnSync(process.env.RIFT_COLLECT, ["collect", manifest, join(f.root,"cache.sqlite"), "--", process.execPath, new URL("web.mjs",import.meta.url).pathname,"collect",facts], {encoding:"utf8"});
      assert.equal(output.status,0,output.stderr);
      const rows = JSON.parse(output.stdout).batch.occurrences;
      assert.deepEqual(rows.map(row => row.target), entries.map(entry => entry.target));
      assert.ok(rows.every(row => row.provider_revision === 1 && row.target.scope.includes("&key=")));
      const request = { source: { unit: f.sources[0].unit, identity: fileIdentity("1") }, category: "references" };
      assert.equal((await collectBuild(f.exported, request, unit => ({ unit, identity: fileIdentity("2") }))).observations.length, 3);
      await writeFile(join(f.root, "theme.css"), "@utility changed{color:red}");
      await assert.rejects(collectBuild(f.exported, request, unit => ({unit, identity: fileIdentity("2")})), /inputs changed/);
    } finally { await rm(f.root, { recursive: true }); }
  }
  assert.equal(targets[0].owner, targets[1].owner);
  assert.notDeepEqual(targets[0].binding, targets[1].binding);
});

test("exported build feeds the Rust candidate publication over framed stdio", async () => {
  const text = "<script setup>function run(){return 1}</script><template><button @click=\"run()\">灯</button></template><style scoped>.card{--c:red;color:var(--c)}</style>";
  const f = await fixture({ "Panel.vue": text }, { "Panel.vue": { language: "vue", scope: "panel" } });
  try {
    f.exported.manifest.category = "calls";
    f.sources[0].path = join(f.root, "Panel.vue");
    const manifest = join(f.root, "manifest.json"), facts = join(f.root, "facts.json");
    await writeFile(manifest, JSON.stringify(f.exported.manifest)); await writeFile(facts, JSON.stringify(f.exported));
    const result = spawnSync(process.env.RIFT_COLLECT, ["collect", manifest, join(f.root, "cache.sqlite"), "--", process.execPath, new URL("web.mjs", import.meta.url).pathname, "collect", facts], { encoding: "utf8" });
    assert.equal(result.status, 0, result.stderr);
    const row = JSON.parse(result.stdout).batch.occurrences[0];
    assert.equal(row.target.candidate.member, "<instance>/run"); assert.equal(row.owner.member, "default");
    assert.equal(row.target.candidate.binding["component.scope"], "panel");
  } finally { await rm(f.root, { recursive: true }); }
});


test("Vue CSS Module and scoped selector references retain their own bindings", async () => {
  const text = '<template><p :class="$style.card" class="plain">灯</p></template><script setup>const ready = true;</script><style module>.card{color:red}</style><style scoped>.\\70 lain{color:blue}</style>';
  const f = await fixture({"Panel.vue": text}, {"Panel.vue": {language:"vue", scope:"panel", modulesOptions:{generateScopedName:"[name]__[local]"}}});
  try {
    const record = f.exported.records[f.sources[0].unit];
    const use = record.observations.find(row => Buffer.from(text).subarray(row.occurrence.start,row.occurrence.end).toString() === "card");
    assert.ok(use);
    const selected = f.sources[0].bindings.declarations.find(entry => entry.range.start === use.target.range.start);
    assert.ok(selected.target.candidate.binding["css.exports"].includes("card"));
    const plain = record.observations.find(row => Buffer.from(text).subarray(row.occurrence.start,row.occurrence.end).toString() === "plain");
    const scoped = f.sources[0].bindings.declarations.find(entry => entry.range.start === plain.target.range.start).target;
    assert.equal(scoped.symbol, "rift://symbol/css/Panel#.plain");
    assert.equal(scoped.candidate.binding["css.scope"], "panel");
  } finally { await rm(f.root,{recursive:true}); }
});


test("selected CSS Module imports bind TSX properties to each stylesheet export", async () => {
  const text = 'import styles from "@theme"; import other from "./other.module.css"; import again from "@theme"; const view = <p className={styles.card + other.card + again.card}/>; function shadow(styles: {card: string}) { return styles.card; }';
  const f = await fixture({"Panel.tsx": text, "theme.module.css": ".\\63 ard{color:red}", "other.module.css": ".card{color:blue}"}, {
    "Panel.tsx": {language:"typescript", imports:{"@theme":"rift://source?namespace=local&path=theme.module.css", "./other.module.css":"rift://source?namespace=local&path=other.module.css"}},
    "theme.module.css": {selected:false, language:"css", modules:true, scope:"theme", modulesOptions:{generateScopedName:"[name]__[local]"}},
    "other.module.css": {selected:false, language:"css", modules:true, scope:"other", modulesOptions:{generateScopedName:"[name]__[local]"}},
  });
  try {
    const record = f.exported.records[f.sources[0].unit];
    const uses = record.observations.filter(row => row.category === "references");
    assert.equal(uses.length, 3);
    assert.deepEqual(uses.map(row => row.target.unit), [f.sources[1].unit, f.sources[2].unit, f.sources[1].unit]);
    for (const [index, use] of uses.entries()) {
      assert.equal(Buffer.from(text).subarray(use.occurrence.start,use.occurrence.end).toString(), "card");
      const selected = f.sources[0].bindings.declarations.find(entry => entry.unit === use.target.unit && entry.range.start === use.target.range.start && entry.range.end === use.target.range.end).target;
      assert.equal(selected.symbol, `rift://symbol/css/${index === 1 ? "other" : "theme"}.module#.card`);
      assert.equal(JSON.parse(selected.candidate.binding["css.exports"]).card, index === 1 ? "other-module__card" : "theme-module__-63-ard");
      assert.equal(selected.candidate.binding["css.scope"], index === 1 ? "other" : "theme");
    }
    assert.equal(record.observations.filter(row => row.category === "imports").length, 3);
    const read = [];
    await collectBuild(f.exported, {source:{unit:f.sources[0].unit,identity:fileIdentity("1")},category:"references"}, unit => {read.push(unit);return {unit,identity:fileIdentity("2")};});
    assert.deepEqual(read.sort(), f.sources.slice(1).map(source => source.unit).sort());
    const manifest = join(f.root, "manifest.json"), facts = join(f.root, "facts.json");
    await writeFile(manifest, JSON.stringify(f.exported.manifest)); await writeFile(facts, JSON.stringify(f.exported));
    const result = spawnSync(process.env.RIFT_COLLECT, ["collect", manifest, join(f.root, "cache.sqlite"), "--", process.execPath, new URL("web.mjs", import.meta.url).pathname, "collect", facts], {encoding:"utf8"});
    assert.equal(result.status, 0, result.stderr);
    const row = result.stdout.trim().split("\n").map(line => JSON.parse(line)).find(row => row.unit === f.sources[0].unit);
    assert.deepEqual(row.batch.occurrences.map(row => row.target.candidate.member), [".card", ".card", ".card"]);
    assert.deepEqual(row.batch.occurrences.map(row => row.target.candidate.binding["css.scope"]), ["theme", "other", "theme"]);
  } finally { await rm(f.root,{recursive:true}); }
});


for (const language of ["vue", "svelte"]) test(`${language} compiler resolves arrow handlers inside the instance scope`, async () => {
  const script = '<script' + (language === "vue" ? ' setup' : '') + '>const run = () => { function nested(){return 1} return nested(); };</script>';
  const text = script + (language === "vue" ? '<template><button @click="run()">go</button></template>' : '<button onclick={run}>go</button>');
  const filename = `Arrow.${language}`;
  const f = await fixture({[filename]:text}, {[filename]:{language,scope:"arrow"}});
  try {
    const binding = f.sources[0].bindings;
    assert.ok(binding.owners.some(owner => owner.member === "<instance>/run/nested"));
    const record = f.exported.records[f.sources[0].unit];
    const use = record.observations.find(row => row.occurrence.start > script.length && Buffer.from(text).subarray(row.occurrence.start,row.occurrence.end).toString() === "run");
    assert.ok(use);
    const selected = binding.declarations.find(entry => entry.range.start === use.target.range.start && entry.range.end === use.target.range.end).target;
    assert.equal(selected.candidate.member, "<instance>/run");
    assert.equal(Buffer.from(text).subarray(use.target.range.start,use.target.range.end).toString(), "run = () => { function nested(){return 1} return nested(); }");
    assert.ok(binding.owners.filter(owner => owner.source.includes("&key=")).every(owner => owner.candidate.binding["component.generated"]));
  } finally { await rm(f.root,{recursive:true}); }
});


test("Tailwind compiler separates same-named utility and variant under its selected prefix", async () => {
  const text = '<p className="tw:beam:beam"/>';
  const f = await fixture({"Panel.tsx":text,"theme.css":"@theme prefix(tw) { --color-custom: red; } @utility beam {color:red} @custom-variant beam (&:hover);"}, {"Panel.tsx":{language:"typescript",tailwind:"rift://source?namespace=local&path=theme.css"}});
  try {
    const record = f.exported.records[f.sources[0].unit];
    assert.deepEqual(record.observations.map(row => Buffer.from(text).subarray(row.occurrence.start,row.occurrence.end).toString()), ["beam", "beam"]);
    const targets = f.sources[0].bindings.declarations.map(entry => entry.target);
    assert.deepEqual(targets.map(target => target.candidate.binding["tailwind.kind"]), ["variant", "utility"]);
    assert.notEqual(targets[0].scope, targets[1].scope);
    assert.notDeepEqual(targets[0].candidate, targets[1].candidate);
  } finally { await rm(f.root,{recursive:true}); }
});


test("Vue template-only components retain compiler-generated default scopes and scoped CSS", async () => {
  const text = '<template>灯<p class="card">go</p></template><style scoped>.card{color:red}</style>';
  const f = await fixture({"Template.vue":text}, {"Template.vue":{language:"vue",scope:"template"}});
  try {
    const binding = f.sources[0].bindings;
    const component = binding.declarations.find(entry => entry.range.start === 0 && entry.range.end === Buffer.byteLength(text)).target;
    assert.equal(component.symbol, "rift://symbol/vue/Template#default");
    assert.ok(component.scope.includes("&key=vue."));
    assert.ok(component.candidate.binding["component.generated"]);
    const use = f.exported.records[f.sources[0].unit].observations.find(row => row.category === "references");
    assert.equal(Buffer.from(text).subarray(use.occurrence.start,use.occurrence.end).toString(), "card");
    assert.deepEqual(use.enclosing, {start:0,end:Buffer.byteLength(text)});
  } finally { await rm(f.root,{recursive:true}); }
});


test("Tailwind retains dynamic class expressions unresolved and resolves complete literal values", async () => {
  const text = '<><p className={"beacon"}/><p className={`beacon ${tone}`}/><p className={on ? "beacon" : "other"}/></>';
  const f = await fixture({"Panel.tsx":text,"theme.css":"@utility beacon {color:red}"}, {"Panel.tsx":{language:"typescript",tailwind:"rift://source?namespace=local&path=theme.css"}});
  try {
    const request = {source:{unit:f.sources[0].unit,identity:fileIdentity("1")},category:"references"};
    const batch = await collectBuild(f.exported,request,unit => ({unit,identity:fileIdentity("2")}));
    const unresolved = batch.observations.filter(row => row.evidence === "unresolved");
    assert.deepEqual(unresolved.map(row => Buffer.from(text).subarray(row.occurrence.start,row.occurrence.end).toString()), ['{`beacon ${tone}`}','{on ? "beacon" : "other"}']);
    const resolved = batch.observations.filter(row => row.evidence === "resolution");
    assert.equal(resolved.length,1);
    assert.equal(Buffer.from(text).subarray(resolved[0].occurrence.start,resolved[0].occurrence.end).toString(),"beacon");
    assert.equal(f.sources[0].bindings.declarations.length,1);
    assert.equal(batch.coverage,"complete");
  } finally { await rm(f.root,{recursive:true}); }
});


for (const specifier of ["./base.module.css", "@base"]) test(`CSS Modules composes uses compiler-loaded exports for ${specifier}`, async () => {
  const text = `.card { composes: base from "${specifier}"; color:red }`;
  const f = await fixture({"style.module.css":text,"base.module.css":".\\62 ase{color:blue}"}, {"style.module.css":{language:"css",modules:true,scope:"style",imports:{"@base":"rift://source?namespace=local&path=base.module.css"},modulesOptions:{generateScopedName:"[name]__[local]"}},"base.module.css":{selected:false,language:"css",modules:true,scope:"base"}});
  try {
    const request = {source:{unit:f.sources[0].unit,identity:fileIdentity("1")},category:"references"};
    const batch = await collectBuild(f.exported,request,unit => ({unit,identity:fileIdentity("2")}));
    assert.equal(batch.observations.length,1);
    const use = batch.observations[0];
    assert.equal(Buffer.from(text).subarray(use.occurrence.start,use.occurrence.end).toString(),"base");
    assert.equal(use.target.unit,f.sources[1].unit);
    const selected = f.sources[0].bindings.declarations.find(entry => entry.unit === use.target.unit && entry.range.end === use.target.range.end).target;
    assert.equal(selected.symbol,"rift://symbol/css/base.module#.base");
    assert.equal(selected.candidate.binding["css.scope"],"base");
    assert.ok(selected.candidate.binding["css.exports"].includes('"base":'));
    const imported = f.exported.records[f.sources[0].unit].observations.find(row => row.category === "imports");
    assert.equal(Buffer.from(text).subarray(imported.occurrence.start, imported.occurrence.end).toString(), `composes: base from "${specifier}";`);
  } finally { await rm(f.root,{recursive:true}); }
});


for (const language of ["vue", "svelte"]) test(`${language} publishes compiler-generated calls and default export aliases`, async () => {
  const text = '<script' + (language === "vue" ? ' setup' : '') + '>function run(){return 1}</script>' + (language === "vue" ? '<template><button @click="()=>run()">go</button></template>' : '<button onclick={()=>run()}>go</button>');
  const f = await fixture({[`Runtime.${language}`]:text}, {[`Runtime.${language}`]:{language,scope:"runtime"}});
  try {
    const claims = f.sources[0].bindings.claims;
    const call = claims.find(row => row.category === "calls" && row.occurrence.target.candidate.member === "<instance>/run");
    assert.ok(call);
    assert.ok(call.occurrence.source.includes("&key="));
    assert.ok(call.occurrence.owner.source.includes("&key="));
    const exported = claims.find(row => row.occurrence.kind === "exports");
    assert.deepEqual(exported.occurrence.kinds,["exports","aliases"]);
    f.exported.manifest.category = "calls";
    const manifest = join(f.root,"manifest.json"), facts = join(f.root,"facts.json");
    await writeFile(manifest,JSON.stringify(f.exported.manifest)); await writeFile(facts,JSON.stringify(f.exported));
    const result = spawnSync(process.env.RIFT_COLLECT,["collect",manifest,join(f.root,"cache.sqlite"),"--",process.execPath,new URL("web.mjs",import.meta.url).pathname,"collect",facts],{encoding:"utf8"});
    assert.equal(result.status,0,result.stderr);
    const batch = JSON.parse(result.stdout).batch;
    assert.ok(batch.occurrences.every(row => row.kind === "calls"));
    assert.ok(batch.occurrences.some(row => row.source === call.occurrence.source && row.owner.source === call.occurrence.owner.source));
    for (let variant=0; variant<5; variant++) {
      const invalid = JSON.parse(JSON.stringify(f.exported.manifest)), bindings = invalid.sources[0].bindings, row = bindings.claims[0].occurrence;
      if (variant===0) row.provider_revision++;
      else if (variant===1) row.target.candidate.binding["web.build"]="foreign";
      else if (variant===2) row.owner.member="foreign";
      else if (variant===3) row.source="rift://source?namespace=local&path=Other.vue#0-5";
      else bindings.claims.push(structuredClone(bindings.claims[0]));
      await writeFile(manifest,JSON.stringify(invalid));
      const refused=spawnSync(process.env.RIFT_COLLECT,["collect",manifest,join(f.root,`refused-${variant}.sqlite`),"--",process.execPath],{encoding:"utf8"});
      assert.equal(refused.status,1,refused.stderr);
      assert.match(refused.stderr,/compiler claim conflicts/);
    }
  } finally { await rm(f.root,{recursive:true}); }
});

for (const request of [String.raw`'./b\61se.css'`, "url(./base.css)", "url( './base.css' )", "'@styles/base' layer(theme) supports(display:grid) screen"]) test(`CSS import selects its build dependency: ${request}`, async () => {
  const text = `@import ${request}; .local{color:red}`;
  const f = await fixture({ "style.css": text, "base.css": ".base{color:red}" }, {
    "style.css": { language: "css", scope: "caller", imports: { "@styles/base": "rift://source?namespace=local&path=base.css" } },
    "base.css": { language: "css", scope: "dependency" }
  });
  try {
    const row = f.exported.records[f.sources[0].unit].observations.find(row => row.category === "imports");
    assert.ok(row);
    const target = f.sources[0].bindings.declarations.find(entry => entry.unit === row.target.unit).target;
    assert.equal(target.candidate.binding["css.scope"], "dependency");
    assert.equal(Buffer.from(text).subarray(row.occurrence.start, row.occurrence.end).toString(), `@import ${request}`);
  } finally { await rm(f.root, { recursive: true }); }
});

for (const language of ["vue", "svelte"]) test(`${language} module export aliases keep the selected authored callable`, async () => {
  const script = `function load(){return 1} export { load as renamed };`;
  const text = language === "vue" ? `<script>${script}</script><template><p/></template>` : `<script module>${script}</script><p/>`;
  const f = await fixture({ [`Panel.${language}`]: text }, { [`Panel.${language}`]: { language, scope: "module-alias" } });
  try {
    const alias = f.sources[0].bindings.claims.find(row => row.occurrence.target.candidate.member === "load");
    assert.deepEqual(alias.occurrence.kinds, ["exports", "aliases"]);
    assert.equal(Buffer.from(text).subarray(...alias.occurrence.source.split("#")[1].split("-").map(Number)).toString(), "load as renamed");
    assert.equal(alias.occurrence.target.scope, f.sources[0].bindings.owners.find(owner => owner.member === "load").source);
  } finally { await rm(f.root, { recursive: true }); }
});

test("Vue instance callable and module default member retain distinct containers", async () => {
  const text = '<script>export default {run(){return 2}}</script><script setup>function run(){return 1}</script><template><button @click="run()">go</button></template>';
  const f = await fixture({"Panel.vue":text}, {"Panel.vue":{language:"vue",scope:"panel"}});
  try {
    const selected = f.sources[0].bindings;
    assert.ok(selected.owners.some(owner => owner.member === "default"));
    assert.ok(selected.owners.some(owner => owner.member === "<instance>/run"));
    const record = f.exported.records[f.sources[0].unit];
    assert.equal(record.coverage, "complete");
    const use = record.observations.find(row => row.occurrence.start > text.indexOf("<template>"));
    assert.equal(selected.declarations.find(entry => entry.range.start === use.target.range.start).target.candidate.member, "<instance>/run");
  } finally { await rm(f.root,{recursive:true}); }
});


test("retained compiler publication returns every selected observation", async () => {
  const unit = "rift://source?namespace=local&path=entry.tsx";
  const observations = Array.from({ length: 20_000 }, (_, index) => ({
    id: String(index), category: "references", occurrence: { start: 0, end: 1 },
    target: null, evidence: "unresolved",
  }));
  const exported = { records: { [unit]: { inputs: [], coverage: "complete", observations } } };
  const result = await collectBuild(exported, { source: { unit }, category: "references" }, () => assert.fail("unexpected support"));
  assert.equal(result.observations.length, 20_000);
  assert.deepEqual(result.observations.map(row => row.id), observations.map(row => row.id));
});


test("injected TypeScript AST retains its captured file identity", () => {
  const text = "function f() {} f();";
  const source = engine.ts.createSourceFile("entry.ts", text, engine.ts.ScriptTarget.ES2022, true);
  const identity = fileIdentity("1");
  const request = { category: "calls", source: { filename: "entry.ts", text, unit: "rift://source?namespace=local&path=entry.ts", identity } };
  const result = collectCalls(engine.ts, request, { source, identity: structuredClone(identity) });
  assert.equal(result.observations.length, 1);
  assert.deepEqual(result.observations[0].target.identity, identity);
  assert.throws(() => collectCalls(engine.ts, request, { source, identity: fileIdentity("2") }), /AST does not describe/);
});
