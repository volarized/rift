import {
  AsteriskIcon,
  BracketsCurlyIcon,
  CheckSquareIcon,
  ClockCounterClockwiseIcon,
  CpuIcon,
  FileTextIcon,
  GlobeHemisphereWestIcon,
  GraphIcon,
  HardDrivesIcon,
  ListMagnifyingGlassIcon,
  MagnifyingGlassIcon,
  PlugsConnectedIcon,
  RankingIcon,
  TextTIcon,
} from "@phosphor-icons/react/ssr";
import type { ReactNode } from "react";

import { FlatDiagram } from "@/components/flat-diagram";
import { Badge } from "@/components/ui/badge";
import { HuggingFace } from "@/components/ui/svgs/huggingFace";
import { Openai } from "@/components/ui/svgs/openai";

const CHART = `
  flowchart BT
    subgraph surface["MCP entrypoints"]
      local_mcp["Local server<br/>Project reads"]
      global_mcp["Global server<br/>Direct MCP"]
    end

    subgraph local["Local index"]
      local_source["Current project"]
      local_text["Text"]
      local_syntax["Syntax"]
      local_static["Static analysis<br/>Resolved calls"]
      local_semantics["Semantics<br/>LSP and in-process engines<br/>Java: jdtls | Kotlin: kotlin-lsp"]
      local_documentation["Documentation"]
      local_context["Revision + origin"]
      local_fts["FTS corpus<br/>Names + signatures + docs + file content"]
      local_vector["Vector corpus<br/>Qualified name + declaration source"]
      local_embeddings["Embedding"]
      local_search["Hybrid search<br/>Identifier + BM25 + vector"]
      local_ranking["Ranking<br/>Weighted reciprocal rank fusion"]
    end

    subgraph global["Global index"]
      global_source["OSS package versions"]
      global_text["Text"]
      global_syntax["Syntax"]
      global_static["Static analysis<br/>Resolved calls"]
      global_semantics["Semantics<br/>Language engines"]
      global_documentation["Documentation"]
      global_context["Revision + origin"]
      global_search["FTS + vector<br/>(hybrid)"]
      global_ranking["Ranking"]
    end

    local_source --> local_text --> local_syntax --> local_static
    local_syntax --> local_semantics
    local_syntax --> local_documentation
    local_source --> local_context
    local_documentation --> local_fts
    local_syntax --> local_vector
    local_vector --> local_embeddings
    local_fts --> local_search
    local_embeddings --> local_search
    local_static --> local_mcp
    local_semantics --> local_mcp
    local_search --> local_ranking
    local_ranking -->|local| local_mcp

    global_source --> global_text --> global_syntax --> global_static
    global_syntax --> global_semantics
    global_syntax --> global_documentation
    global_source --> global_context
    global_text --> global_search
    global_static --> global_search
    global_semantics --> global_search
    global_documentation --> global_search
    global_context --> global_search
    global_search --> global_ranking
    global_ranking --> global_mcp
    global_ranking -. "API with project package context (global or all)" .-> local_mcp
`;

const LAYERED_LOGOS = new Set(["css", "html", "javascript", "svelte", "typescript", "vue"]);

function Logo({ name, size = 24 }: { name: string; size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" aria-hidden="true">
      <image
        href={`${process.env.NEXT_PUBLIC_BASE_PATH ?? ""}/icons/svgl/${name}.svg`}
        width="24"
        height="24"
        className={LAYERED_LOGOS.has(name) ? "grayscale" : "brightness-0 dark:invert"}
      />
    </svg>
  );
}

const ICONS: Record<string, ReactNode> = {
  local_mcp: <Logo name="mcp" />,
  global_mcp: <Logo name="mcp" />,
  local_source: <HardDrivesIcon size={24} />,
  global_source: <GlobeHemisphereWestIcon size={24} />,
  local_text: <TextTIcon size={24} />,
  global_text: <TextTIcon size={24} />,
  local_syntax: <BracketsCurlyIcon size={24} />,
  global_syntax: <BracketsCurlyIcon size={24} />,
  local_static: <GraphIcon size={24} />,
  global_static: <GraphIcon size={24} />,
  local_semantics: <GraphIcon size={24} />,
  global_semantics: <GraphIcon size={24} />,
  local_documentation: <FileTextIcon size={24} />,
  global_documentation: <FileTextIcon size={24} />,
  local_context: <ClockCounterClockwiseIcon size={24} />,
  global_context: <ClockCounterClockwiseIcon size={24} />,
  local_fts: <TextTIcon size={24} />,
  local_vector: <GraphIcon size={24} />,
  local_embeddings: <CpuIcon size={24} />,
  local_search: <MagnifyingGlassIcon size={24} />,
  global_search: <MagnifyingGlassIcon size={24} />,
  local_ranking: <RankingIcon size={24} />,
  global_ranking: <RankingIcon size={24} />,
};

export function CodebaseIntelligence() {
  return (
    <section aria-label="Codebase intelligence" className="not-prose my-10">
      <div className="border-b border-border pb-4 font-mono text-xs text-muted-foreground">
        <span>Overview</span>
      </div>
      <FlatDiagram
        chart={CHART}
        alt="Static analysis connects calls to declarations using syntax. Language servers and in-process engines supply semantic facts, including jdtls for Java and kotlin-lsp for Kotlin when configured. The global index holds facts for collected package versions. Local hybrid search combines identifier, BM25, and vector rankings through weighted reciprocal rank fusion."
        variant="soft"
        icons={ICONS}
        nodeBadges={{
          global_static: "Planned",
          local_documentation: "Planned",
          global_documentation: "Planned",
          global_search: "Planned",
        }}
        connectorRoutes={{
          "global_ranking->global_mcp": { from: "top", to: "bottom" },
          "global_ranking->local_mcp": { from: "left", to: "right" },
        }}
        nodePanels={{
          local_embeddings: {
            title: "Embedding",
            layout: "column",
            minWidth: 460,
            minDepth: 220,
            options: [
              {
                label: "Local",
                note: "Hugging Face / workspace directory",
                icon: <HuggingFace width="100%" height="100%" aria-hidden="true" />,
                weight: 1.4,
              },
              {
                label: "OpenAI-compatible",
                badge: "Planned",
                icon: (
                  <Openai width="100%" height="100%" className="dark:invert" aria-hidden="true" />
                ),
              },
            ],
          },
        }}
        metrics={{
          label: 15,
          note: 13,
          icon: 24,
          gutter: 12,
          margin: 24,
          rankSep: 48,
          nodeSep: 28,
          minDepth: 88,
        }}
        className="mx-auto my-8"
      />
    </section>
  );
}

const CAPABILITY_ICONS = {
  Text: <TextTIcon size={14} />,
  Syntax: <BracketsCurlyIcon size={14} />,
  "Static analysis": <GraphIcon size={14} />,
  LSP: <PlugsConnectedIcon size={14} />,
  "In-process engine": <CpuIcon size={14} />,
  "TypeScript checker": <CheckSquareIcon size={14} />,
  "Static collection": <ListMagnifyingGlassIcon size={14} />,
  "Compiler analysis": <CpuIcon size={14} />,
} satisfies Record<string, ReactNode>;

type Capability = keyof typeof CAPABILITY_ICONS;
type CapabilityEntry = Capability | { name: Capability; status: "Planned" };

interface LanguageSummary {
  name: string;
  logos: string[];
  icon?: ReactNode;
  local: Capability[];
  global?: CapabilityEntry[];
  globalPlanned?: boolean;
  description: string;
  wide?: boolean;
}

const LANGUAGES: LanguageSummary[] = [
  {
    name: "Any language",
    logos: [],
    icon: <AsteriskIcon size={24} />,
    local: ["Text", "LSP"],
    description:
      "Every visible UTF-8 file can participate in local text search. Any configured language identity can start an LSP process, but structured declarations and edge traversal still require a shipped syntax provider.",
    wide: true,
  },
  {
    name: "Rust",
    logos: ["rust"],
    local: ["Syntax", "Static analysis", "LSP"],
    global: ["Syntax", "Static analysis", "LSP"],
    description:
      "Tree-sitter extracts declarations. Static analysis resolves calls through supported module paths and bindings. A configured rust-analyzer supplies additional references.",
  },
  {
    name: "Python",
    logos: ["python"],
    local: ["Syntax", "In-process engine", "LSP"],
    global: ["Syntax", "In-process engine", "LSP"],
    description:
      "Tree-sitter extracts declarations. Local analysis can use embedded ty or an installed language server such as ty or Pyright. Package publications can include LSP facts for global reads.",
  },
  {
    name: "JavaScript / TypeScript",
    logos: ["javascript", "typescript"],
    local: ["Syntax", "Static analysis", "LSP", "TypeScript checker"],
    global: ["Syntax", "Static analysis", "LSP", { name: "TypeScript checker", status: "Planned" }],
    description:
      "Separate syntax providers parse JavaScript, TypeScript, and TSX. Rift resolves supported imports and references in JavaScript and TypeScript through static analysis. A configured TypeScript language server adds semantic facts.",
  },
  {
    name: "Java",
    logos: ["java"],
    local: ["Syntax", "LSP", "Static collection", "Compiler analysis"],
    global: [
      "Syntax",
      { name: "Static collection", status: "Planned" },
      { name: "Compiler analysis", status: "Planned" },
    ],
    description:
      "Tree-sitter extracts declarations from .java files, including nested types and record components. A configured Eclipse JDT Language Server (jdtls) resolves references.",
  },
  {
    name: "Kotlin",
    logos: ["kotlin"],
    local: ["Syntax", "LSP", "Static collection", "Compiler analysis"],
    global: [
      "Syntax",
      { name: "Static collection", status: "Planned" },
      { name: "Compiler analysis", status: "Planned" },
    ],
    description:
      "Tree-sitter extracts declarations from .kt and .kts files, including companion objects and extension functions. A configured Kotlin Language Server (kotlin-lsp) resolves references.",
  },
  {
    name: "HTML",
    logos: ["html"],
    local: ["Syntax", "LSP"],
    description:
      "HTML reads preserve elements, attributes, and source references. Embedded scripts and styles keep their byte ranges in the HTML file.",
  },
  {
    name: "CSS",
    logos: ["css"],
    local: ["Syntax", "LSP"],
    description:
      "Stylesheets expose selectors, properties, custom properties, and at-rules. Tailwind context adds authored @apply names and supported custom utilities.",
  },
  {
    name: "Vue",
    logos: ["vue"],
    local: ["Syntax", "LSP"],
    global: ["Syntax", "LSP"],
    globalPlanned: true,
    description:
      "Vue templates retain directives and expressions. Declarations from embedded scripts and styles point into the .vue file.",
  },
  {
    name: "Svelte",
    logos: ["svelte"],
    local: ["Syntax", "LSP"],
    global: ["Syntax", "LSP"],
    globalPlanned: true,
    description:
      "Svelte templates retain control-flow blocks and expressions. Script and style declarations keep their byte ranges in the .svelte file.",
  },
  {
    name: "Angular",
    logos: ["angular"],
    local: ["Syntax", "LSP"],
    global: ["Syntax", "LSP"],
    globalPlanned: true,
    description:
      "Rift links literal inline and external templates to components that import Component from @angular/core. Template reads preserve bindings, pipes, and control-flow blocks.",
  },
  {
    name: "C / C++ / Cython",
    logos: [],
    local: ["Syntax", "LSP"],
    description:
      "Syntax providers extract native declarations and include syntax. The .h extension selects C by default. C++ headers require explicit language selection. Cython keeps its own source identity for .pyx, .pxd, and .pxi files.",
  },
  {
    name: "Markdown / JSON / JSONC / YAML / TOML",
    logos: [],
    local: ["Syntax"],
    description:
      "Syntax providers extract document structure and declarations, so documentation and configuration can participate in structured reads alongside program source.",
  },
];

function CapabilityRow({
  label,
  icon,
  capabilities,
  planned,
}: {
  label: string;
  icon: ReactNode;
  capabilities: CapabilityEntry[];
  planned?: boolean;
}) {
  return (
    <div className="flex flex-wrap items-center gap-3">
      <div className="flex min-w-20 items-center gap-2 font-mono text-[10px] uppercase tracking-wide text-muted-foreground">
        {icon}
        {label}:
      </div>
      <div className="flex flex-wrap gap-2">
        {capabilities.map((entry) => {
          const { name, status } =
            typeof entry === "string" ? { name: entry, status: null } : entry;
          return (
            <Badge
              key={name}
              variant="outline"
              className="gap-1.5 rounded-md font-mono text-[10px]"
            >
              {CAPABILITY_ICONS[name]}
              {name}
              {status ? (
                <span className="rounded-sm bg-secondary px-1 text-[9px] text-secondary-foreground">
                  {status}
                </span>
              ) : null}
            </Badge>
          );
        })}
      </div>
      {planned ? (
        <Badge variant="secondary" className="rounded-sm px-1.5 py-0 text-[9px]">
          Planned
        </Badge>
      ) : null}
    </div>
  );
}

export function CodebaseLanguages() {
  return (
    <div className="not-prose my-8 grid gap-4 lg:grid-cols-2">
      {LANGUAGES.map((language) => (
        <section
          key={language.name}
          className={`rounded-none border border-border bg-card p-3 sm:p-4 ${language.wide ? "lg:col-span-2" : ""}`}
        >
          <div className="mb-2 flex items-center gap-3">
            {language.logos.length ? (
              <div className="flex shrink-0 gap-2">
                {language.logos.map((logo) => (
                  <Logo key={logo} name={logo} />
                ))}
              </div>
            ) : (
              <span className="shrink-0" aria-hidden="true">
                {language.icon ?? <FileTextIcon size={24} />}
              </span>
            )}
            <h3 className="text-sm font-medium">{language.name}</h3>
          </div>
          <div className="mb-3 grid gap-1.5">
            <CapabilityRow
              label="Local"
              icon={<HardDrivesIcon size={14} />}
              capabilities={language.local}
            />
            {language.global ? (
              <CapabilityRow
                label="Global"
                icon={<GlobeHemisphereWestIcon size={14} />}
                capabilities={language.global}
                planned={language.globalPlanned}
              />
            ) : null}
          </div>
          <p className="text-sm leading-relaxed text-muted-foreground">{language.description}</p>
        </section>
      ))}
    </div>
  );
}
