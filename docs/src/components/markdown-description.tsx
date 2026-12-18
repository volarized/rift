import { evaluate } from "@mdx-js/mdx";
import { applyMdxPreset } from "fumadocs-mdx/config";
import defaultMdxComponents from "fumadocs-ui/mdx";
import * as runtime from "react/jsx-runtime";
import config from "../../source.config";

/** Render schema descriptions with the same Markdown options as the docs pages. */
export async function MarkdownDescription({ children }: { children: string }) {
  const mdxOptions =
    typeof config.mdxOptions === "function" ? await config.mdxOptions() : config.mdxOptions;
  const options = await applyMdxPreset(mdxOptions)("runtime");
  const { default: Content } = await evaluate(children, {
    ...options,
    ...runtime,
    format: "md",
  });
  return <Content components={defaultMdxComponents} />;
}
