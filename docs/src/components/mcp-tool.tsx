import type { JsonSchema } from "@/components/json-tree";
import type { McpToolDefinition } from "@/components/mcp.generated";
import { Badge } from "@/components/ui/badge";

export type { McpToolDefinition } from "@/components/mcp.generated";

export function McpTool({ tool }: { tool: McpToolDefinition }) {
  const input = tool.input_schema as JsonSchema;
  const planned = input["rift:since"] === undefined;
  return (
    <section
      id={`tool-${tool.name}`}
      className="not-prose my-8 scroll-mt-24 border-y border-border py-5"
    >
      <header>
        <div className="flex flex-wrap items-center gap-2">
          <h3 className="m-0 font-mono text-lg font-medium tracking-tight">{tool.name}</h3>
          {planned ? (
            <Badge
              variant="outline"
              className="font-mono text-[0.625rem] uppercase tracking-[0.12em]"
            >
              Planned
            </Badge>
          ) : null}
        </div>
        <p className="mt-2 max-w-3xl whitespace-pre-line text-sm leading-relaxed text-muted-foreground">
          {tool.description}
        </p>
      </header>
    </section>
  );
}
