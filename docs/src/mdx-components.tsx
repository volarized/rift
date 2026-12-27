import { Tab } from "fumadocs-ui/components/tabs";
import defaultMdxComponents from "fumadocs-ui/mdx";
import type { MDXComponents } from "mdx/types";
import { AgentTabs } from "@/components/agent-tabs";
import { CliCommandReference, CliEnvironment } from "@/components/cli-reference";
import { ItemTabs } from "@/components/item-tabs";
import { McpToolReference } from "@/components/mcp-tool-reference";
import { PlatformTabs } from "@/components/platform-tabs";
import { VersionBadge } from "@/components/version-badge";

export function getMDXComponents(components?: MDXComponents): MDXComponents {
  return Object.assign(
    {
      ...defaultMdxComponents,
      AgentTabs,
      CliCommand: CliCommandReference,
      CliEnvironment,
      McpTool: McpToolReference,
      PlatformTabs,
      Tab,
      Tabs: ItemTabs,
      VersionBadge,
    },
    components,
  );
}
