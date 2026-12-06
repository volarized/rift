"use client";

import { Dialog } from "@base-ui/react/dialog";
import { Maximize2, X } from "lucide-react";
import { type JsonSchema, PayloadTree } from "@/components/json-tree";
import type { McpToolDefinition } from "@/components/mcp.generated";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";

export type { McpToolDefinition } from "@/components/mcp.generated";

function JsonShape({
  fullscreen = false,
  label,
  schema,
}: {
  fullscreen?: boolean;
  label: "input" | "output";
  schema: JsonSchema;
}) {
  const authored =
    Array.isArray(schema.examples) && schema.examples.length > 0 ? schema.examples : undefined;
  const exampleLabel = label === "input" ? "Request" : "Response";
  const payload = authored ? (
    <div>
      {authored.map((example, index) => (
        <div
          key={JSON.stringify(example)}
          className={index > 0 ? "min-w-max border-t border-border" : "min-w-max"}
        >
          <div className="px-2 pt-3 font-sans text-xs font-semibold text-foreground">
            {authored.length > 1 ? `${exampleLabel} ${index + 1}:` : `${exampleLabel}:`}
          </div>
          <PayloadTree schema={schema} value={example} />
        </div>
      ))}
    </div>
  ) : null;

  return (
    <div
      className={
        fullscreen
          ? "flex min-h-0 min-w-0 flex-col overflow-hidden bg-background"
          : "flex max-h-[85vh] min-w-0 flex-col overflow-hidden bg-background"
      }
    >
      <div className="flex shrink-0 items-center border-b border-border px-3 py-2 font-mono text-[0.6875rem] uppercase tracking-[0.16em] text-muted-foreground">
        <span>{label}</span>
      </div>
      <div className="min-h-0 min-w-0 flex-1 overflow-auto">{payload}</div>
    </div>
  );
}

export function McpTool({ tool }: { tool: McpToolDefinition }) {
  const input = tool.input_schema as JsonSchema;
  const output = (tool.output_schema ?? {}) as JsonSchema;
  const planned = input["rift:since"] === undefined;
  return (
    <section
      id={`tool-${tool.name}`}
      className="not-prose my-8 scroll-mt-24 border-y border-border py-5"
    >
      <header className="mb-4">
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
      <Dialog.Root>
        <div className="overflow-hidden border border-border bg-border">
          <div className="flex items-center justify-between border-b border-border bg-background px-3 py-1.5">
            <span className="font-mono text-[0.6875rem] uppercase tracking-[0.16em] text-muted-foreground">
              Examples
            </span>
            <Dialog.Trigger
              render={
                <Button
                  variant="ghost"
                  size="icon-xs"
                  aria-label={`Open ${tool.name} examples in fullscreen`}
                />
              }
            >
              <Maximize2 aria-hidden="true" />
            </Dialog.Trigger>
          </div>
          <div className="grid grid-cols-1 gap-px md:grid-cols-[minmax(0,1fr)_minmax(0,2fr)]">
            <JsonShape label="input" schema={input} />
            <JsonShape label="output" schema={output} />
          </div>
        </div>
        <Dialog.Portal>
          <Dialog.Backdrop className="fixed inset-0 z-50 bg-black/60 backdrop-blur-sm" />
          <Dialog.Viewport className="fixed inset-0 z-[60] flex p-2 sm:p-4">
            <Dialog.Popup className="flex min-h-0 w-full flex-col overflow-hidden border border-border bg-background shadow-2xl outline-none">
              <div className="flex shrink-0 items-center justify-between border-b border-border px-3 py-2">
                <Dialog.Title className="font-mono text-sm font-medium">
                  {tool.name} examples
                </Dialog.Title>
                <Dialog.Close
                  render={
                    <Button
                      variant="ghost"
                      size="icon-sm"
                      aria-label={`Close ${tool.name} examples fullscreen view`}
                    />
                  }
                >
                  <X aria-hidden="true" />
                </Dialog.Close>
              </div>
              <div className="grid min-h-0 flex-1 grid-cols-1 grid-rows-2 gap-px bg-border md:grid-cols-[minmax(0,1fr)_minmax(0,2fr)] md:grid-rows-1">
                <JsonShape fullscreen label="input" schema={input} />
                <JsonShape fullscreen label="output" schema={output} />
              </div>
            </Dialog.Popup>
          </Dialog.Viewport>
        </Dialog.Portal>
      </Dialog.Root>
    </section>
  );
}
