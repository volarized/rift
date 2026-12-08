import { Tabs, TabsList, TabsTrigger } from "fumadocs-ui/components/tabs";
import type { ReactNode } from "react";

/** Agents in tab order, each with its logo under `public/icons/svgl/` when the docs carry one. */
const AGENTS: { name: string; logo?: string }[] = [
  { name: "Claude Code", logo: "claude-code" },
  { name: "Codex", logo: "codex" },
  { name: "Omnigent", logo: "omnigent" },
  { name: "Zed", logo: "zed" },
  { name: "VS Code", logo: "vscode" },
  { name: "OpenCode" },
];

/** Multicolour marks whose shapes need their own light and dark fills to stay readable. */
const LAYERED_LOGOS = new Set(["omnigent"]);

/** The value fumadocs derives from a `<Tab value="...">` label. */
const tabValue = (name: string) => name.toLowerCase().replace(/\s+/g, "-");

/**
 * One tab per coding agent, each trigger carrying the agent's logo. Content comes from
 * `<Tab value="Claude Code">` children in MDX, matched by the agent's name.
 */
export function AgentTabs({ children }: { children: ReactNode }) {
  return (
    <Tabs defaultValue={tabValue(AGENTS[0].name)}>
      <TabsList>
        {AGENTS.map(({ name, logo }) => (
          <TabsTrigger key={name} value={tabValue(name)}>
            {logo && (
              <svg viewBox="0 0 24 24" aria-hidden="true">
                <image
                  href={`${process.env.NEXT_PUBLIC_BASE_PATH ?? ""}/icons/svgl/${logo}.svg`}
                  width="24"
                  height="24"
                  className={LAYERED_LOGOS.has(logo) ? "grayscale" : "brightness-0 dark:invert"}
                />
              </svg>
            )}
            {name}
          </TabsTrigger>
        ))}
      </TabsList>
      {children}
    </Tabs>
  );
}
