import { Tabs, TabsList } from "fumadocs-ui/components/tabs";
import { Blocks, type LucideIcon } from "lucide-react";
import type { ReactNode } from "react";
import { TabTrigger } from "@/components/tab-trigger";

/**
 * Agents in tab order. A preset agent names its logo under `public/icons/svgl/`; a tab
 * without a brand mark carries a lucide icon instead.
 */
const AGENTS: ({ name: string; logo: string } | { name: string; icon: LucideIcon })[] = [
  { name: "Claude Code", logo: "claude-code" },
  { name: "Codex", logo: "codex" },
  { name: "Omnigent", logo: "omnigent" },
  { name: "Zed", logo: "zed" },
  { name: "VS Code", logo: "vscode" },
  { name: "OpenCode", logo: "opencode" },
  { name: "Other", icon: Blocks },
];

/** Multicolour marks whose shapes need their own light and dark fills to stay readable. */
const LAYERED_LOGOS = new Set(["omnigent", "opencode"]);

/** The value fumadocs derives from a `<Tab value="...">` label. */
const tabValue = (name: string) => name.toLowerCase().replace(/\s+/g, "-");

/**
 * One tab per coding agent, each trigger carrying the agent's logo. Content comes from
 * `<Tab value="Claude Code">` children in MDX, matched by the agent's name. `agents` names
 * the tabs a page shows; without it, every agent has one.
 */
export function AgentTabs({ agents, children }: { agents?: string[]; children: ReactNode }) {
  const shown = agents ? AGENTS.filter((agent) => agents.includes(agent.name)) : AGENTS;

  return (
    <Tabs defaultValue={tabValue(shown[0].name)}>
      <TabsList>
        {shown.map((agent) => (
          <TabTrigger key={agent.name} value={tabValue(agent.name)}>
            {"icon" in agent ? (
              <agent.icon aria-hidden="true" />
            ) : (
              <svg viewBox="0 0 24 24" aria-hidden="true">
                <image
                  href={`${process.env.NEXT_PUBLIC_BASE_PATH ?? ""}/icons/svgl/${agent.logo}.svg`}
                  width="24"
                  height="24"
                  className={
                    LAYERED_LOGOS.has(agent.logo) ? "grayscale" : "brightness-0 dark:invert"
                  }
                />
              </svg>
            )}
            {agent.name}
          </TabTrigger>
        ))}
      </TabsList>
      {children}
    </Tabs>
  );
}
