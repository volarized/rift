// Export compiler-selected component and stylesheet bindings from admitted build inputs.
import { readFile, writeFile, stat } from "node:fs/promises";
import * as filesystem from "node:fs";
import { createRequire } from "node:module";
import { resolve, dirname } from "node:path";
import { pathToFileURL, fileURLToPath } from "node:url";
import { serve, offsets } from "./javascript.mjs";

const MAX_BYTES = 8 << 20;
const MAX_FACTS = 100_000;
const Language = Object.freeze({ Vue: "vue", Svelte: "svelte", Css: "css", TypeScript: "typescript", JavaScript: "javascript", Tailwind: "tailwind" });
const Member = Object.freeze({ Default: "default", Instance: "<instance>", Setup: "setup", Render: "render" });
const Directive = Object.freeze({ Import: "import" });
const CssKeyword = Object.freeze({ Composes: "composes", From: "from", Var: "var", Url: "url" });
const TailwindKind = Object.freeze({ Utility: "utility", Variant: "variant" });
const range = (offsets, start, end) => ({ start: offsets[start], end: offsets[end] });
const fragment = name => encodeURIComponent(name).replace(/%3A/gi, ":");
const keyValue = value => encodeURIComponent(value).replace(/%(2F|3A|40|21|24|27|28|29|2A|2C|3B|3D)/g, value => decodeURIComponent(value));
const selectedStat = value => [value.size, value.mtimeNs, value.ctimeNs, value.ino].map(String);
const selectorIdentity = selector => {
  const normalized = selector.clone();
  normalized.walk(node => { if (node.raws) delete node.raws.value; if (typeof node.value === "string") node.value = node.value; });
  return normalized.toString().trim();
};
const typeChecker = (ts, ast) => {
  const host = { getSourceFile: file => file === ast.fileName ? ast : undefined, getDefaultLibFileName: () => "", writeFile() {}, getCurrentDirectory: () => "", getDirectories: () => [], fileExists: file => file === ast.fileName, readFile: () => undefined, getCanonicalFileName: file => file, useCaseSensitiveFileNames: () => true, getNewLine: () => "\n" };
  return ts.createProgram([ast.fileName], { noLib: true, noResolve: true }, host).getTypeChecker();
};

async function json(path) {
  const data = await readFile(path);
  if (data.length > MAX_BYTES) throw new Error("build input exceeds byte bound");
  return JSON.parse(data);
}

export function engines(entry) {
  const require = createRequire(resolve(entry));
  if (typeof require("typescript").createProgram !== "function") throw new Error("selected TypeScript engine does not expose its compiler API");
  return { vue: require("@vue/compiler-sfc"), svelte: require("svelte/compiler"),
    ts: require("typescript"), postcss: require("postcss"), selectors: require("postcss-selector-parser"),
    unescapeCss: require(resolve(dirname(require.resolve("postcss-selector-parser")), "util/unesc.js")).default,
    modules: require("postcss-modules"), moduleLoader: require(resolve(dirname(require.resolve("postcss-modules")), "FileSystemLoader.js")).default, trace: require("@jridgewell/trace-mapping"),
    tailwind: require("@tailwindcss/node"), values: require("postcss-value-parser") };
}

/** Compile only selected files and their admitted stylesheet imports for one build revision. */
export async function exportBuild(engine, manifest, build, root) {
  if (!Number.isSafeInteger(build.revision) || build.revision < 1 || !build.id || manifest.sources.length > 512) {
    throw new Error("invalid selected build or source bound");
  }
  const sources = new Map(manifest.sources.map(source => [resolve(root, source.path), source]));
  const loaded = new Map();
  let activeInputs;
  let capturedBytes = 0;
  const load = async path => {
    path = resolve(path);
    activeInputs?.add(path);
    if (!sources.has(path)) throw new Error(`stylesheet is outside admitted build: ${path}`);
    if (!loaded.has(path)) {
      const before = selectedStat(await stat(path, { bigint: true }));
      const text = await readFile(path, "utf8");
      if (Buffer.byteLength(text) > MAX_BYTES) throw new Error("source exceeds byte bound");
      const after = selectedStat(await stat(path, { bigint: true }));
      if (before.some((value, index) => value !== after[index])) throw new Error("source changed during compilation");
      capturedBytes += Buffer.byteLength(text);
      if (capturedBytes > (64 << 20)) throw new Error("build source bytes exceeded");
      loaded.set(path, { ...sources.get(path), path, text, bytes: offsets(text), state: before });
    }
    return loaded.get(path);
  };
  const records = {};
  let factBytes = 0;
  const admitFact = value => {
    factBytes += Buffer.byteLength(JSON.stringify(value));
    if (factBytes > MAX_BYTES / 2) throw new Error("build fact byte bound exceeded");
    return value;
  };
  for (const [path, original] of sources) {
    original.path = path;
    if (original.selected === false) continue;
    activeInputs = new Set();
    const source = await load(path);
    const sourceBytes = source.bytes;
    const selection = build.files[source.unit];
    if (!selection || !Object.values(Language).includes(selection.language)) throw new Error("source has no selected compiler");
    const binding = { "web.build": build.id, "component.scope": selection.scope ?? path };
    const memberName = (language, name) => [Language.Vue, Language.Svelte].includes(language) ? name.split("/").map(fragment).join("/") : fragment(name);
    const address = source.bindings?.source ?? `rift://source?namespace=local&path=${source.filename.split("/").map(encodeURIComponent).join("/")}`;
    const declarations = [];
    const anchors = new Map();
    const observations = [];
    const owners = [];
    const claims = [];
    const contribution = selected => ({ candidate: selected.candidate, symbol: selected.symbol, provider: "web", member: selected.candidate.member, source: selected.scope ?? selected.source });
    const claim = (category, kind, source, owner, target, kinds = [kind]) => {
      if (claims.length === MAX_FACTS) throw new Error("compiler claim bound exceeded");
      claims.push(admitFact({ category, occurrence: { source, key: `${kind}.${claims.length}`, owner, target, kind, kinds,
        provider: "engine", provider_revision: build.revision, producer: { name: "web.compiler", revision: build.producer_revision }, derivation: "resolution" } }));
    };
    const target = (language, name, physical, scope, extra = {}, targetFile = source.filename) => ({
      candidate: { owner: `rift://symbol/local/~/${language}/${targetFile.replace(/\.[^.]+$/, "").split("/").map(fragment).join("/")}#${memberName(language, name)}`,
        binding: { ...binding, ...extra }, provider: "web", member: name },
      symbol: `rift://symbol/${language}/${targetFile.replace(/\.[^.]+$/, "").split("/").map(fragment).join("/")}#${memberName(language, name)}`,
      source: physical, scope,
    });
    const bind = (unit, anchor, selected) => {
      const key = `${unit}:${anchor.start}-${anchor.end}`;
      const existing = anchors.get(key);
      if (existing && JSON.stringify(existing.target) !== JSON.stringify(selected)) throw new Error("compiler anchor has conflicting targets");
      if (!existing) {
        if (declarations.length === MAX_FACTS) throw new Error("build fact bound exceeded");
        const entry = admitFact({ unit, range: anchor, target: selected }); anchors.set(key, entry); declarations.push(entry);
      }
    };
    const add = (category, occurrence, selected, anchor = occurrence, unit = source.unit) => {
      if (observations.length === MAX_FACTS) throw new Error("build fact bound exceeded");
      bind(unit, anchor, selected);
      observations.push(admitFact({ id: String(observations.length), category, occurrence, target: { unit, range: anchor }, evidence: "resolution" }));
    };
    const unresolvedClass = (start, end) => {
      if (!selection.tailwind) return;
      if (observations.length === MAX_FACTS) throw new Error("build fact bound exceeded");
      observations.push(admitFact({ id: String(observations.length), category: "references", occurrence: range(sourceBytes, start, end), target: null, evidence: "unresolved" }));
    };
    const authored = span => `${address}#${span.start}-${span.end}`;
    let styleBlocks = [];
    let hostAst;
    const classValues = [];
    const moduleUses = [];
    const moduleImports = [];
    const collectModuleSyntax = (ast, offset = 0) => {
      const checker = typeChecker(engine.ts, ast);
      const visit = node => {
        if (engine.ts.isImportDeclaration(node) && engine.ts.isStringLiteral(node.moduleSpecifier) && node.importClause?.name) {
          const unit = selection.imports?.[node.moduleSpecifier.text];
          if (unit) moduleImports.push({ unit, span: range(sourceBytes, offset + node.getStart(ast), offset + node.end) });
        }
        if (engine.ts.isPropertyAccessExpression(node) && engine.ts.isIdentifier(node.expression)) {
          const imported = checker.getSymbolAtLocation(node.expression)?.declarations?.find(declaration => engine.ts.isImportClause(declaration));
          const unit = imported && selection.imports?.[imported.parent.moduleSpecifier.text];
          if (unit) moduleUses.push({ module: unit, name: node.name.text, at: offset + node.name.getStart(ast) });
        }
        engine.ts.forEachChild(node, visit);
      };
      visit(ast);
    };
    const moduleDefinitions = new Map();
    const classDefinitions = new Map();
    const fullSpan = range(sourceBytes, 0, source.text.length);
    if (selection.language === Language.Vue || selection.language === Language.Svelte) {
      let code, map, blocks;
      if (!selection.scope) throw new Error("component build requires its selected scope id");
      if (selection.language === Language.Vue) {
        const parsed = engine.vue.parse(source.text, { filename: path });
        if (parsed.errors.length) throw parsed.errors[0];
        const descriptor = parsed.descriptor;
        if (descriptor.script || descriptor.scriptSetup) {
          const script = engine.vue.compileScript(descriptor, { ...selection.script, id: selection.scope, inlineTemplate: true });
          code = script.content; map = script.map;
        } else {
          const template = engine.vue.compileTemplate({ source: descriptor.template?.content ?? "", inMap: descriptor.template?.map, filename: path, id: selection.scope, scoped: descriptor.styles.some(block => block.scoped) });
          if (template.errors.length) throw template.errors[0];
          code = template.code; map = template.map;
        }
        blocks = [[descriptor.script, false], [descriptor.scriptSetup, true]].filter(([block]) => block);
        styleBlocks = descriptor.styles.map(block => ({ text: block.content, offset: block.loc.start.offset, scoped: block.scoped, modules: block.module }));
        hostAst = descriptor.template?.ast;
      } else {
        const result = engine.svelte.compile(source.text, { ...selection.compiler, filename: path, modernAst: true, cssHash: () => selection.scope });
        code = result.js.code; map = result.js.map; hostAst = result.ast;
        blocks = [[result.ast.module, false], [result.ast.instance, true]].filter(([block]) => block).map(([block, instance]) => [{ content: source.text.slice(block.content.start, block.content.end), loc: { start: { offset: block.content.start } } }, instance]);
        if (result.ast.css) styleBlocks = [{ text: source.text.slice(result.ast.css.content.start, result.ast.css.content.end), offset: result.ast.css.content.start, scoped: true }];
      }
      const scopes = [], exports = [];
      for (const [block, instance] of blocks) {
        const ast = engine.ts.createSourceFile(path + ".ts", block.content, engine.ts.ScriptTarget.Latest, true);
        collectModuleSyntax(ast, block.loc.start.offset);
        const visit = (node, parent = instance ? Member.Instance : "") => {
          let enclosing = parent;
          if ((engine.ts.isFunctionDeclaration(node) && node.body && node.name) ||
              (engine.ts.isVariableDeclaration(node) && engine.ts.isIdentifier(node.name) && node.initializer && engine.ts.isFunctionLike(node.initializer))) {
            const span = range(sourceBytes, block.loc.start.offset + node.getStart(ast), block.loc.start.offset + node.end);
            const name = `${parent ? parent + "/" : ""}${node.name.text}`;
            const selected = target(selection.language, name, authored(span), authored(span));
            scopes.push({ start: block.loc.start.offset + node.getStart(ast), end: block.loc.start.offset + node.end, span, target: selected });
            owners.push({ candidate: selected.candidate, symbol: selected.symbol, provider: "web", member: name, source: authored(span) });
            enclosing = name;
          }
          engine.ts.forEachChild(node, child => visit(child, enclosing));
        };
        visit(ast);
        const checker = typeChecker(engine.ts, ast);
        for (const statement of ast.statements) if (engine.ts.isExportDeclaration(statement) && !statement.moduleSpecifier && statement.exportClause && engine.ts.isNamedExports(statement.exportClause)) {
          for (const alias of statement.exportClause.elements) {
            const declaration = checker.getExportSpecifierLocalTargetSymbol(alias)?.valueDeclaration;
            if (declaration) exports.push({ at: block.loc.start.offset + alias.getStart(ast), end: block.loc.start.offset + alias.end,
              declaration: block.loc.start.offset + declaration.getStart(ast) });
          }
        }
      }
      scopes.sort((left, right) => left.start - right.start);
      const enclosingScopes = [];
      for (const scope of scopes) {
        while (enclosingScopes.length && enclosingScopes.at(-1).end <= scope.start) enclosingScopes.pop();
        scope.parent = enclosingScopes.at(-1); enclosingScopes.push(scope);
      }
      const scopeAt = position => {
        let left = 0, right = scopes.length;
        while (left < right) { const mid = (left + right) >>> 1; if (scopes[mid].start <= position) left = mid + 1; else right = mid; }
        let scope = scopes[left - 1];
        while (scope && position >= scope.end) scope = scope.parent;
        return scope;
      };
      const ast = engine.ts.createSourceFile(path + ".generated.ts", code, engine.ts.ScriptTarget.Latest, true);
      const checker = typeChecker(engine.ts, ast);
      const traced = new engine.trace.TraceMap(map);
      const lineStarts = [0];
      for (let at = 0; at < source.text.length; at++) if (source.text[at] === "\n") lineStarts.push(at + 1);
      const originalOffset = node => {
        const position = ast.getLineAndCharacterOfPosition(node.getStart(ast));
        const mapped = engine.trace.originalPositionFor(traced, { line: position.line + 1, column: position.character });
        if (mapped.line === null) return null;
        return lineStarts[mapped.line - 1] + mapped.column;
      };
      let entry;
      for (const statement of ast.statements) {
        if (engine.ts.isFunctionDeclaration(statement) && (engine.ts.getModifiers(statement)?.some(modifier => modifier.kind === engine.ts.SyntaxKind.DefaultKeyword) ||
            selection.language === Language.Vue && !blocks.length && statement.name?.text === Member.Render)) entry = statement;
        if (engine.ts.isExportAssignment(statement) && !statement.isExportEquals) {
          const exported = statement.expression;
          if (engine.ts.isObjectLiteralExpression(exported)) entry = exported.properties.find(property => engine.ts.isMethodDeclaration(property) && property.name?.getText(ast) === Member.Setup);
          else if (engine.ts.isIdentifier(exported)) entry = checker.getSymbolAtLocation(exported)?.valueDeclaration;
        }
      }
      const generatedFunctions = new Map();
      const visit = node => {
        if (engine.ts.isFunctionLike(node) && node.body) {
          const key = `${selection.language}.${source.unit}.${node.getStart(ast)}-${node.end}`;
          const generatedSource = `rift://source?namespace=local&key=${keyValue(key)}`;
          const mapped = originalOffset(node.name ?? node);
          if (node === entry || mapped === null || !scopeAt(mapped)) {
            if (generatedFunctions.size === MAX_FACTS) throw new Error("generated scope bound exceeded");
            const selected = admitFact(target(selection.language, Member.Default, generatedSource, generatedSource, { "component.generated": key }));
            generatedFunctions.set(node, selected); owners.push(contribution(selected));
          }
        }
        if (engine.ts.isIdentifier(node)) {
          const declaration = checker.getSymbolAtLocation(node)?.valueDeclaration;
          if (declaration && declaration !== node.parent && declaration.getSourceFile() === ast) {
            const mapped = originalOffset(declaration.name ?? declaration);
            const scope = mapped === null ? null : scopeAt(mapped);
            const at = originalOffset(node);
            if (scope && at !== null && source.text.slice(at, at + node.text.length) === node.text) {
              const occurrence = range(sourceBytes, at, at + node.text.length);
              const category = engine.ts.isCallExpression(node.parent) && node.parent.expression === node ? "calls" : "references";
              add(category, occurrence, scope.target, scope.span);
            }
          }
        }
        engine.ts.forEachChild(node, visit);
      };
      visit(ast);
      const runtime = node => {
        if (engine.ts.isCallExpression(node)) {
          let enclosing = node.parent;
          while (enclosing && !engine.ts.isFunctionLike(enclosing)) enclosing = enclosing.parent;
          const generatedOwner = generatedFunctions.get(enclosing);
          const declaration = checker.getSymbolAtLocation(node.expression)?.valueDeclaration;
          if (generatedOwner && declaration?.getSourceFile() === ast) {
            const mapped = originalOffset(declaration.name ?? declaration);
            const physical = mapped === null ? null : scopeAt(mapped);
            const selected = physical?.target ?? generatedFunctions.get(declaration.initializer ?? declaration);
            if (selected) {
              if (physical) bind(source.unit, physical.span, selected);
              const key = `${generatedOwner.candidate.binding["component.generated"]}/call/${node.getStart(ast)}`;
              claim("calls", "calls", `rift://source?namespace=local&key=${keyValue(key)}`, contribution(generatedOwner), selected);
            }
          }
        }
        engine.ts.forEachChild(node, runtime);
      };
      runtime(ast);
      const defaultTarget = generatedFunctions.get(entry);
      if (defaultTarget) bind(source.unit, fullSpan, defaultTarget);
      const component = target(selection.language, Member.Default, authored(fullSpan), defaultTarget?.scope);
      const componentOwner = { candidate: component.candidate, symbol: component.symbol, provider: "web", member: Member.Default, source: authored(fullSpan) };
      owners.push(componentOwner);
      for (const alias of exports) {
        const selected = scopeAt(alias.declaration);
        if (selected) {
          bind(source.unit, selected.span, selected.target);
          claim("imports", "exports", authored(range(sourceBytes, alias.at, alias.end)), componentOwner, selected.target, ["exports", "aliases"]);
        }
      }
      if (defaultTarget) claim("imports", "exports", authored(fullSpan), componentOwner, defaultTarget, ["exports", "aliases"]);
      const pending = [hostAst];
      const seen = new WeakSet();
      let visited = 0;
      while (pending.length) {
        const node = pending.pop();
        if (!node || typeof node !== "object" || seen.has(node)) continue;
        seen.add(node);
        if (++visited > MAX_FACTS) throw new Error("component AST bound exceeded");
        if (selection.language === Language.Vue && node.type === 6 && node.name === "class" && node.value) {
          const written = node.value.loc.source;
          classValues.push({ text: node.value.content, start: node.value.loc.start.offset + (written.startsWith('"') || written.startsWith("'") ? 1 : 0) });
        }
        if (selection.language === Language.Vue && node.type === 7 && node.name === "bind" && node.arg?.content === "class" && node.exp) {
          unresolvedClass(node.exp.loc.start.offset, node.exp.loc.end.offset);
          const parsed = engine.ts.createSourceFile("expression.ts", node.exp.loc.source, engine.ts.ScriptTarget.Latest, true);
          const expression = parsed.statements[0]?.expression;
          if (expression && engine.ts.isPropertyAccessExpression(expression) && engine.ts.isIdentifier(expression.expression)) {
            moduleUses.push({ module: expression.expression.text, name: expression.name.text, at: node.exp.loc.start.offset + expression.name.getStart(parsed) });
          }
        }
        if (selection.language === Language.Svelte && node.type === "Attribute" && node.name === "class" && Array.isArray(node.value)) {
          if (node.value.length === 1 && node.value[0].type === "Text") classValues.push({ text: node.value[0].data, start: node.value[0].start });
          else unresolvedClass(node.start, node.end);
        }
        for (const [key, value] of Object.entries(node)) if (!["parent", "metadata", "loc"].includes(key) && value && typeof value === "object") pending.push(...(Array.isArray(value) ? value : [value]));
      }
    } else if ([Language.TypeScript, Language.JavaScript].includes(selection.language)) {
      const ast = engine.ts.createSourceFile(path, source.text, engine.ts.ScriptTarget.Latest, true);
      collectModuleSyntax(ast);
      const visit = node => {
        if (engine.ts.isJsxAttribute(node) && ["class", "className"].includes(node.name.text) && node.initializer) {
          const value = engine.ts.isJsxExpression(node.initializer) ? node.initializer.expression : node.initializer;
          if (value && (engine.ts.isStringLiteral(value) || engine.ts.isNoSubstitutionTemplateLiteral(value)) && value.getText(ast).slice(1, -1) === value.text) {
            classValues.push({ text: value.text, start: value.getStart(ast) + 1 });
          } else unresolvedClass(node.initializer.getStart(ast), node.initializer.end);
        }
        engine.ts.forEachChild(node, visit);
      };
      visit(ast);
    } else if (selection.language === Language.Css) {
      styleBlocks = [{ text: source.text, offset: 0, modules: selection.modules }];
    }
    if (selection.tailwind) {
      const entry = [...sources].find(([, source]) => source.unit === selection.tailwind)?.[0];
      if (!entry) throw new Error("Tailwind entry is not admitted");
      const sheet = await load(entry);
      const dependencies = [];
      await engine.tailwind.compile(sheet.text, { base: dirname(entry), from: entry, onDependency: path => dependencies.push(path) });
      const design = await engine.tailwind.__unstable__loadDesignSystem(sheet.text, { base: dirname(entry) });
      for (const dependency of dependencies) {
        if (activeInputs.size === 512) throw new Error("build dependency bound exceeded");
        activeInputs.add(dependency);
        if (!loaded.has(dependency)) loaded.set(dependency, { state: selectedStat(await stat(dependency, { bigint: true })) });
      }
      for (const value of classValues) for (const match of value.text.matchAll(/\S+/g)) {
        const token = match[0];
        if (!design.candidatesToCss([token])[0]) { unresolvedClass(value.start + match.index, value.start + match.index + token.length); continue; }
        const parsed = design.parseCandidate(token);
        if (!parsed.length) { unresolvedClass(value.start + match.index, value.start + match.index + token.length); continue; }
        let depth = 0, begin = 0;
        const segments = [];
        for (let index = 0; index < token.length; index++) {
          if ("[(".includes(token[index])) depth++;
          if ("])".includes(token[index])) depth--;
          if (token[index] === ":" && depth === 0) { segments.push([begin, index]); begin = index + 1; }
        }
        segments.push([begin, token.length]);
        for (const [index, [begin, end]] of segments.entries()) {
          if (index === 0 && design.theme.prefix) continue;
          const name = token.slice(begin, end);
          const kind = index === segments.length - 1 ? TailwindKind.Utility : TailwindKind.Variant;
          if (kind === TailwindKind.Variant && !design.parseVariant(name)) continue;
          const at = value.start + match.index + begin;
          const generatedSource = `rift://source?namespace=local&key=${keyValue(`tailwind.${sheet.unit}.${kind}.${name}`)}`;
          add("references", range(sourceBytes, at, at + name.length), target(Language.Tailwind, name, generatedSource, generatedSource, { "tailwind.build": build.id, "tailwind.candidate": token, "tailwind.kind": kind }, sheet.filename));
        }
      }
    }
    const styles = styleBlocks.map(block => ({ block, sheet: source }));
    const compiledModules = new Set();
    for (const imported of moduleImports) {
      const entry = [...sources].find(([, source]) => source.unit === imported.unit)?.[0];
      if (!entry || build.files[imported.unit]?.language !== Language.Css || !build.files[imported.unit]?.modules) throw new Error("CSS Module import has no selected module compilation");
      const sheet = await load(entry);
      const span = range(sheet.bytes, 0, sheet.text.length);
      const address = `rift://source?namespace=local&path=${sheet.filename.split("/").map(encodeURIComponent).join("/")}`;
      const physical = `${address}#${span.start}-${span.end}`;
      add("imports", imported.span, target(Language.Css, Member.Default, physical, physical, { "css.module": String(build.files[imported.unit].modules) }, sheet.filename), span, sheet.unit);
      if (!compiledModules.has(sheet.unit)) {
        styles.push({ block: { text: sheet.text, offset: 0, modules: true, moduleBinding: imported.unit }, sheet });
        compiledModules.add(sheet.unit);
      }
    }
    for (const { block, sheet } of styles) {
      const sheetBytes = sheet.bytes;
      const sheetAddress = `rift://source?namespace=local&path=${sheet.filename.split("/").map(encodeURIComponent).join("/")}`;
      const root = engine.postcss.parse(block.text, { from: sheet.path });
      const definitions = new Map();
      const stylesheetBinding = { "css.scope": build.files[sheet.unit]?.scope ?? selection.scope ?? sheet.unit };
      const define = (name, span, extra = {}) => {
        const physical = sheet.unit === source.unit ? authored(span) : `${sheetAddress}#${span.start}-${span.end}`;
        const selected = target(Language.Css, name, physical, physical, { ...stylesheetBinding, ...extra }, sheet.filename);
        const entry = { span, target: selected, unit: sheet.unit };
        const group = definitions.get(name) ?? []; group.push(entry); definitions.set(name, group);
        bind(sheet.unit, span, selected);
        return entry;
      };
      let modules;
      const moduleDependencies = new Map();
      const moduleResolutions = new Map();
      if (sheet.unit === source.unit && selection.language === Language.Vue) {
        const compiled = await engine.vue.compileStyleAsync({ source: block.text, filename: path, id: selection.scope, scoped: block.scoped });
        if (compiled.errors.length) throw compiled.errors[0];
      }
      if (block.modules) {
        const resolver = async (request, importer) => {
          const unit = build.files[sheet.unit]?.imports?.[request];
          const admitted = unit && [...sources].find(([, source]) => source.unit === unit)?.[0];
          if (unit && !admitted || !unit && !request.startsWith(".") && !request.startsWith("/")) throw new Error("CSS Module import has no selected resolution");
          const selected = await load(admitted || fileURLToPath(new URL(request, pathToFileURL(importer))));
          moduleResolutions.set(`${importer}\0${request}`, selected);
          return selected.path;
        };
        class Loader extends engine.moduleLoader {
          constructor(root, plugins, resolver) { super(root, plugins, resolver, filesystem); }
          async fetch(request, importer, ...rest) {
            const tokens = await super.fetch(request, importer, ...rest);
            const selected = moduleResolutions.get(`${importer}\0${request}`);
            if (selected) moduleDependencies.set(`${importer}\0${request}`, { sheet: selected, tokens });
            return tokens;
          }
        }
        const processed = await engine.postcss([engine.modules({ Loader, ...(build.files[sheet.unit]?.modulesOptions ?? selection.modulesOptions), resolve: resolver, getJSON: (_file, tokens) => { modules = tokens; } })]).process(block.text, { from: sheet.path });
        if (processed.css.length > MAX_BYTES) throw new Error("compiled stylesheet exceeds byte bound");
      }
      root.walkRules(rule => {
        const selectors = engine.selectors().astSync(rule.selector);
        selectors.each(selector => {
          const written = selector.toString();
          const start = block.offset + rule.source.start.offset + (selector.sourceIndex ?? 0) + (written.length - written.trimStart().length);
          const span = range(sheetBytes, start, start + written.trim().length);
          const definition = define(selectorIdentity(selector), span, modules ? { "css.module": String(block.modules), "css.exports": JSON.stringify(modules) } : {});
          if (!modules) selector.walkClasses(node => {
            const group = classDefinitions.get(node.value) ?? [];
            group.push(definition); classDefinitions.set(node.value, group);
          });
          if (modules) selector.walkClasses(node => {
            if (modules[node.value]) {
              const key = `${block.moduleBinding ?? (block.modules === true ? "$style" : block.modules)}.${node.value}`;
              const group = moduleDefinitions.get(key) ?? []; group.push(definition); moduleDefinitions.set(key, group);
            }
          });
        });
      });
      root.walkDecls(declaration => {
        if (declaration.prop.startsWith("--")) {
          const at = block.offset + declaration.source.start.offset;
          define(engine.selectors().astSync(declaration.prop).first.first.value, range(sheetBytes, at, at + declaration.prop.length));
        }
      });
      if (sheet.unit !== source.unit) continue;
      root.walkDecls(declaration => {
        engine.values(declaration.value).walk(node => {
          if (node.type !== "function" || node.value !== CssKeyword.Var) return;
          const argument = node.nodes.find(child => child.type === "word");
          if (!argument?.value.startsWith("--")) return;
          const name = engine.selectors().astSync(argument.value).first.first.value;
          const valueStart = declaration.source.start.offset + declaration.toString().indexOf(declaration.value);
          const at = block.offset + valueStart + argument.sourceIndex;
          for (const definition of definitions.get(name) ?? []) add("references", range(sourceBytes, at, at + argument.value.length), definition.target, definition.span);
        });
      });
      const compositions = [];
      const compositionDefinitions = new Map();
      if (modules) root.walkDecls(CssKeyword.Composes, node => compositions.push(node));
      for (const node of compositions) {
        const values = engine.values(node.value).nodes.filter(node => !["space", "comment"].includes(node.type));
        const from = values.findIndex(node => node.type === "word" && node.value === CssKeyword.From);
        const dependency = from >= 0 && values[from + 1]?.type === "string" && moduleDependencies.get(`${sheet.path}\0${values[from + 1].value}`);
        if (!dependency) continue;
        const imported = dependency.sheet;
        if (!compositionDefinitions.has(imported.path)) {
          const definitions = new Map();
          engine.postcss.parse(imported.text, { from: imported.path }).walkRules(rule => engine.selectors().astSync(rule.selector).each(selector => selector.walkClasses(node => {
            const start = rule.source.start.offset + (selector.sourceIndex ?? 0);
            const group = definitions.get(node.value) ?? [];
            group.push({ name: selectorIdentity(selector), span: range(imported.bytes, start, start + selector.toString().length) });
            definitions.set(node.value, group);
          })));
          compositionDefinitions.set(imported.path, definitions);
        }
        const importedAddress = `rift://source?namespace=local&path=${imported.filename.split("/").map(encodeURIComponent).join("/")}`;
        for (const name of values.slice(0, from).filter(node => node.type === "word")) {
          if (!dependency.tokens[name.value]) continue;
          const at = block.offset + node.source.start.offset + node.toString().indexOf(node.value) + name.sourceIndex;
          for (const definition of compositionDefinitions.get(imported.path).get(name.value) ?? []) {
            const span = definition.span, physical = `${importedAddress}#${span.start}-${span.end}`;
            const selected = target(Language.Css, definition.name, physical, physical,
              { "css.scope": build.files[imported.unit]?.scope ?? imported.unit, "css.module": "true", "css.exports": JSON.stringify(dependency.tokens) }, imported.filename);
            add("references", range(sourceBytes, at, at + name.value.length), selected, span, imported.unit);
          }
        }
        const span = range(imported.bytes, 0, imported.text.length), physical = `${importedAddress}#${span.start}-${span.end}`;
        add("imports", range(sourceBytes, block.offset + node.source.start.offset, block.offset + node.source.end.offset),
          target(Language.Css, Member.Default, physical, physical, stylesheetBinding, imported.filename), span, imported.unit);
      }
      const imports = [];
      root.walkAtRules(Directive.Import, node => imports.push(node));
      for (const node of imports) {
        const value = engine.values(node.params).nodes.find(node => node.type !== "space" && node.type !== "comment");
        const rawRequest = value?.type === "string" ? value.value
          : value?.type === "function" && value.value.toLowerCase() === CssKeyword.Url && value.nodes.length === 1
            && ["string", "word"].includes(value.nodes[0].type) ? value.nodes[0].value : undefined;
        if (!rawRequest) continue;
        const request = engine.unescapeCss(rawRequest);
        const selectedUnit = selection.imports?.[request];
        const selectedPath = selectedUnit && [...sources].find(([, source]) => source.unit === selectedUnit)?.[0];
        const url = new URL(request, pathToFileURL(path));
        if (!selectedPath && url.protocol !== "file:") continue;
        const imported = await load(selectedPath ?? fileURLToPath(url));
        const span = range(imported.bytes, 0, imported.text.length);
        const physical = `rift://source?namespace=local&path=${imported.filename.split("/").map(encodeURIComponent).join("/")}#${span.start}-${span.end}`;
        const selected = target(Language.Css, Member.Default, physical, physical, { "css.scope": build.files[imported.unit]?.scope ?? imported.unit }, imported.filename);
        const at = block.offset + node.source.start.offset;
        add("imports", range(sourceBytes, at, at + node.toString().length), selected, span, imported.unit);
      }
    }
    for (const value of classValues) for (const match of value.text.matchAll(/\S+/g)) {
      const at = value.start + match.index;
      for (const definition of classDefinitions.get(match[0]) ?? []) add("references", range(sourceBytes, at, at + match[0].length), definition.target, definition.span);
    }
    for (const use of moduleUses) {
      for (const definition of moduleDefinitions.get(`${use.module}.${use.name}`) ?? []) {
        add("references", range(sourceBytes, use.at, use.at + use.name.length), definition.target, definition.span, definition.unit);
      }
    }
    original.bindings = { unit: source.unit, source: address, provider: "engine", provider_revision: build.revision,
      producer: { name: "web.compiler", revision: build.producer_revision }, owners, declarations, claims };
    const ownerRanges = owners.filter(owner => owner.source.startsWith(address + "#")).map(owner => {
      const [start, end] = owner.source.slice(owner.source.lastIndexOf("#") + 1).split("-").map(Number);
      return { start, end };
    }).sort((left, right) => left.start - right.start || right.end - left.end);
    const stack = [];
    for (const owner of ownerRanges) {
      while (stack.length && stack.at(-1).end <= owner.start) stack.pop();
      owner.parent = stack.at(-1); stack.push(owner);
    }
    for (const observation of observations) {
      let left = 0, right = ownerRanges.length;
      while (left < right) { const mid = (left + right) >>> 1; if (ownerRanges[mid].start <= observation.occurrence.start) left = mid + 1; else right = mid; }
      let owner = ownerRanges[left - 1];
      while (owner && owner.end < observation.occurrence.end) owner = owner.parent;
      if (owner) observation.enclosing = { start: owner.start, end: owner.end };
    }
    records[source.unit] = { path, state: source.state, observations, coverage: "complete", inputs: [...activeInputs].map(path => ({ path, state: loaded.get(path).state, unit: loaded.get(path).unit })) };
  }
  return { manifest, records };
}

/** Publish retained compiler observations only while their selected input stats still agree. */
export async function collectBuild(exported, request, readSource) {
  const retained = exported.records[request.source.unit];
  if (!retained) return { coverage: "unsupported", observations: [] };
  const support = new Map([[request.source.unit, request.source]]);
  for (const input of retained.inputs) {
    if (input.unit && !support.has(input.unit)) {
      const source = await readSource(input.unit);
      if (!source) throw new Error("build dependency is absent from admitted inventory");
      support.set(input.unit, source);
    }
    const state = selectedStat(await stat(input.path, { bigint: true }));
    if (input.state.some((value, index) => value !== state[index])) throw new Error("selected build inputs changed");
  }
  const observations = [];
  for (const row of retained.observations) {
    if (row.category !== request.category) continue;
    if (observations.length === request.observations_max) return { coverage: "partial", observations };
    if (!row.target) {
      const { category: _category, ...observation } = row;
      observations.push(observation); continue;
    }
    if (!support.has(row.target.unit)) support.set(row.target.unit, await readSource(row.target.unit));
    const source = support.get(row.target.unit);
    if (!source) throw new Error("compiler target is absent from admitted inventory");
    const { category: _category, ...observation } = row;
    observations.push({ ...observation, target: { ...row.target, source_sha256: source.sha256 } });
  }
  return { coverage: retained.coverage, observations };
}

if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
  const [mode, first, second, third, fourth] = process.argv.slice(2);
  if (mode === "export" && first && second && third && fourth) {
    const exported = await exportBuild(engines(first), await json(third), await json(second), dirname(resolve(third)));
    const manifest = JSON.stringify(exported.manifest), facts = JSON.stringify(exported);
    if (Buffer.byteLength(manifest) > MAX_BYTES || Buffer.byteLength(facts) > MAX_BYTES) throw new Error("build output exceeds byte bound");
    await writeFile(fourth, manifest);
    await writeFile(fourth + ".facts.json", facts);
  } else if (mode === "collect" && first && !second) {
    const exported = await json(first);
    await serve((request, readSource) => collectBuild(exported, request, readSource));
  } else throw new Error("usage: web.mjs export ENGINES_PACKAGE BUILD MANIFEST OUTPUT | collect FACTS");
}
