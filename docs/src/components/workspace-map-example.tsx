import {
  CodeIcon,
  FileTextIcon,
  FoldersIcon,
  MapTrifoldIcon,
  PackageIcon,
  PlayIcon,
} from "@phosphor-icons/react/ssr";
import { ServerCodeBlock } from "fumadocs-ui/components/codeblock.rsc";
import { ExampleTabs } from "@/components/example-tabs";
import { IconCard } from "@/components/icon-card";
import { Badge } from "@/components/ui/badge";

import examples from "./workspace-examples.generated.json";

const { map: example } = examples;

type MapLanguage = {
  language: string;
  files: number;
  symbols: number;
  enabled?: boolean;
  syntax?: boolean;
  execution?: boolean;
  include?: string[];
  exclude?: string[];
  lsp?: { process: string; state: string };
};

type WorkspaceMap = {
  revision: string;
  languages?: MapLanguage[];
  modules?: { path: string; files: number; symbols: number }[];
  entry_points?: string[];
  docs?: string[];
  packages?: MapPackage[];
};

type MapPackage = {
  manager: string;
  name: string;
  kind: "version" | "requirement" | "minimum" | "channel" | "not_declared";
  version?: string;
  file?: string;
};

const versionLabels: Record<MapPackage["kind"], string> = {
  version: "Version",
  requirement: "Version requirement",
  minimum: "Minimum version",
  channel: "Channel",
  not_declared: "Version",
};

const exampleMap = example.json as WorkspaceMap;
const languageNames: Record<string, string> = {
  markdown: "Markdown",
  rust: "Rust",
  toml: "TOML",
};

export async function WorkspaceMapExample() {
  const inUse: MapLanguage[] = [];
  const unused: string[] = [];
  for (const language of exampleMap.languages ?? []) {
    if (language.files > 0 || language.symbols > 0) {
      inUse.push(language);
    } else {
      unused.push(language.language);
    }
  }
  const call = await ServerCodeBlock({
    code: JSON.stringify(example.arguments, null, 2),
    lang: "json",
    codeblock: {
      title: "resources/read",
      className: "m-0 rounded-none border-0 shadow-none",
    },
  });

  const json = await ServerCodeBlock({
    code: JSON.stringify(example.json, null, 2),
    lang: "json",
    codeblock: {
      title: "rift://map",
      className:
        "m-0 rounded-none border-0 shadow-none [&_pre]:w-full [&_pre]:break-words [&_pre]:whitespace-pre-wrap",
      viewportProps: { "aria-label": "Map JSON", className: "max-h-[32rem]" },
    },
  });

  const text = await ServerCodeBlock({
    code: example.text,
    lang: "text",
    codeblock: {
      title: "rift://map",
      className:
        "m-0 rounded-none border-0 shadow-none [&_pre]:w-full [&_pre]:break-words [&_pre]:whitespace-pre-wrap",
      viewportProps: { "aria-label": "Map text", className: "max-h-[32rem]" },
    },
  });

  return (
    <ExampleTabs
      mcp={call}
      text={text}
      json={json}
      visualization={
        <figure className="@container m-0 p-4" aria-label="Map of the example project">
          <figcaption className="flex flex-wrap items-center justify-between gap-3 border p-4">
            <span className="flex items-center gap-3">
              <MapTrifoldIcon size={24} weight="light" aria-hidden="true" />
              <span>
                <span className="block font-mono text-sm">rift://map</span>
                <span className="text-xs text-muted-foreground">Example project</span>
              </span>
            </span>
            <Badge variant="outline" className="font-mono text-xs text-muted-foreground">
              {exampleMap.revision}
            </Badge>
          </figcaption>
          <div aria-hidden="true" className="mx-auto h-6 w-px bg-border" />
          <div className="grid gap-3 @min-[32rem]:grid-cols-2">
            <IconCard icon={FoldersIcon} title="Directories">
              {exampleMap.modules?.map((module) => (
                <div key={module.path} className="mt-3">
                  <code className="text-foreground">{module.path}/</code>
                  <p className="mt-1 text-xs">
                    {module.files} {module.files === 1 ? "file" : "files"}, {module.symbols}{" "}
                    {module.symbols === 1 ? "symbol" : "symbols"}
                  </p>
                </div>
              ))}
            </IconCard>
            <IconCard icon={CodeIcon} title="Languages">
              <dl className="mt-3 space-y-3">
                {inUse.map((language) => (
                  <div
                    key={language.language}
                    className="space-y-1 border-b pb-3 last:border-b-0 last:pb-0"
                  >
                    <dt className="text-sm text-foreground">
                      {languageNames[language.language] ?? language.language}:{" "}
                      <span className="text-xs text-muted-foreground">
                        {language.files} {language.files === 1 ? "file" : "files"} |{" "}
                        {language.symbols} {language.symbols === 1 ? "symbol" : "symbols"}
                      </span>
                    </dt>
                    {language.include && language.include.length > 0 && (
                      <dd className="break-words font-mono text-xs">
                        include: {language.include.join(", ")}
                      </dd>
                    )}
                    {language.exclude && language.exclude.length > 0 && (
                      <dd className="break-words font-mono text-xs">
                        exclude: {language.exclude.join(", ")}
                      </dd>
                    )}
                    <dd className="flex flex-wrap gap-x-2 text-xs">
                      {language.enabled === true && <span>Enabled</span>}
                      {language.enabled === false && <span>Disabled</span>}
                      {language.syntax === true && <span>Syntax</span>}
                      {language.execution === true && <span>Execution</span>}
                      {language.lsp && (
                        <span>
                          <code>{language.lsp.process}</code> {language.lsp.state}
                        </span>
                      )}
                    </dd>
                  </div>
                ))}
              </dl>
              {unused.length > 0 && (
                <p className="mt-3 border-t pt-3 text-xs">
                  unused, but can be configured: <code>[{unused.join(", ")}]</code>
                </p>
              )}
            </IconCard>
            <IconCard icon={FileTextIcon} title="Documentation">
              {exampleMap.docs?.map((path) => (
                <p key={path} className="mt-3 break-words font-mono text-foreground">
                  {path}
                </p>
              ))}
            </IconCard>
            <IconCard icon={PackageIcon} title="Dependencies">
              {exampleMap.packages?.map((pkg) => (
                <div key={pkg.name} className="mt-3">
                  <div className="flex flex-wrap items-center gap-2">
                    <code className="text-foreground">{pkg.name}</code>
                    <Badge variant="outline" className="font-mono">
                      {pkg.manager}
                    </Badge>
                  </div>
                  <p className="mt-2 flex flex-wrap gap-x-2 text-xs">
                    <span>
                      {versionLabels[pkg.kind]}:{" "}
                      <span className="font-mono">{pkg.version ?? "not declared"}</span>
                    </span>
                    {pkg.file && <code className="text-muted-foreground">{pkg.file}</code>}
                  </p>
                </div>
              ))}
            </IconCard>
            {exampleMap.entry_points && (
              <IconCard icon={PlayIcon} title="Entry points" className="@min-[32rem]:col-span-2">
                {exampleMap.entry_points.map((symbol) => (
                  <p key={symbol} className="mt-3 break-all font-mono text-xs text-foreground">
                    {symbol}
                  </p>
                ))}
              </IconCard>
            )}
          </div>
        </figure>
      }
    />
  );
}
