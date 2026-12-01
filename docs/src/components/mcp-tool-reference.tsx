import type { McpDocument } from "@/components/mcp.generated";
import { McpTool } from "@/components/mcp-tool";
import mcpJson from "../../public/mcp.json";

const mcpDocument = mcpJson as McpDocument;

export function McpToolReference({ name }: { name: string }) {
  const tool = mcpDocument.tools.find((candidate) => candidate.name === name);
  if (!tool) throw new Error(`MCP schema has no tool named ${name}`);

  return <McpTool tool={tool} />;
}
