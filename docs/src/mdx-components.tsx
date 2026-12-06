import { Tab, Tabs } from "fumadocs-ui/components/tabs";
import defaultMdxComponents from "fumadocs-ui/mdx";
import type { MDXComponents } from "mdx/types";
import { AgentTabs } from "@/components/agent-tabs";
import { CliCommandIndex, CliCommandReference, CliEnvironment } from "@/components/cli-reference";
import { McpToolReference } from "@/components/mcp-tool-reference";
import { PlatformTabs } from "@/components/platform-tabs";
import { VersionBadge } from "@/components/version-badge";

// The overrides merge through `Object.assign` rather than a spread.
// `MDXComponents` carries an index signature over every JSX intrinsic
// element, `@react-three/fiber` augments that set with three.js elements
// whose props resolve to `never`, and spreading the parameter into an object
// literal makes TypeScript re-check those members against the signature,
// where `Component<never>` is not assignable. `Object.assign` copies the same
// own properties, last argument winning, without that re-check.
export function getMDXComponents(components?: MDXComponents): MDXComponents {
  return Object.assign(
    {
      ...defaultMdxComponents,
      AgentTabs,
      CliCommand: CliCommandReference,
      CliCommandIndex,
      CliEnvironment,
      McpTool: McpToolReference,
      PlatformTabs,
      Tab,
      Tabs,
      VersionBadge,
    },
    components,
  );
}
