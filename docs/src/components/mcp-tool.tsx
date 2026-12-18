import type { JsonSchema } from "@/components/json-tree";
import { MarkdownDescription } from "@/components/markdown-description";
import type { McpToolDefinition } from "@/components/mcp.generated";
import { Badge } from "@/components/ui/badge";

export type { McpToolDefinition } from "@/components/mcp.generated";

export async function McpTool({ tool }: { tool: McpToolDefinition }) {
  const input = tool.input_schema as JsonSchema;
  const planned = input["rift:since"] === undefined;
  const description = await MarkdownDescription({ children: tool.description ?? "" });
  return (
    <section id={`tool-${tool.name}`} className="my-8 scroll-mt-24 border-y border-border py-5">
      <header>
        <div className="not-prose flex flex-wrap items-center gap-2">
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
        <div className="prose prose-sm mt-2 max-w-3xl text-sm leading-relaxed text-muted-foreground [&>:first-child]:mt-0 [&>:last-child]:mb-0">
          {description}
        </div>
      </header>
    </section>
  );
}
