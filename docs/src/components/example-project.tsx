import { ServerCodeBlock } from "fumadocs-ui/components/codeblock.rsc";
import { Files, Folder } from "fumadocs-ui/components/files";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "fumadocs-ui/components/tabs";
import { FileIcon } from "lucide-react";

import { Badge } from "@/components/ui/badge";
import examples from "./workspace-examples.generated.json";

export type ExampleFile = {
  path: string;
  language: string;
  code: string;
  excerpt?: boolean;
};

type ExampleProjectProps = {
  files?: ExampleFile[];
  defaultPath?: string;
  badge?: string;
  label?: string;
};

type FolderNode = {
  files: string[];
  folders: Map<string, FolderNode>;
};

function FileButton({ path }: { path: string }) {
  return (
    <TabsTrigger
      value={path}
      className="w-full justify-start rounded-none border-0 px-2 py-1.5 font-mono font-normal hover:bg-fd-accent focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-ring data-[state=active]:bg-fd-accent data-[state=active]:text-fd-accent-foreground"
    >
      <FileIcon aria-hidden="true" />
      {path.split("/").at(-1)}
    </TabsTrigger>
  );
}

/** Groups file paths into folders, keeping each folder's files before its subfolders. */
function layout(paths: string[]): FolderNode {
  const root: FolderNode = { files: [], folders: new Map() };
  for (const path of paths) {
    let node = root;
    for (const segment of path.split("/").slice(0, -1)) {
      let child = node.folders.get(segment);
      if (!child) {
        child = { files: [], folders: new Map() };
        node.folders.set(segment, child);
      }
      node = child;
    }
    node.files.push(path);
  }
  return root;
}

function FolderEntries({ node }: { node: FolderNode }) {
  return (
    <>
      {node.files.map((path) => (
        <FileButton key={path} path={path} />
      ))}
      {[...node.folders].map(([name, child]) => (
        <Folder key={name} name={name} defaultOpen>
          <FolderEntries node={child} />
        </Folder>
      ))}
    </>
  );
}

export async function ExampleProject({
  files = examples.files,
  defaultPath = "src/config.rs",
  badge = "Rust",
  label = "Example project",
}: ExampleProjectProps) {
  const previews = await Promise.all(
    files.map(async (file) => ({
      path: file.path,
      content: await ServerCodeBlock({
        code: file.code,
        lang: file.language,
        codeblock: {
          title: `${file.path}${file.excerpt ? " (excerpt)" : ""}`,
          className:
            "m-0 rounded-none border-0 shadow-none [&_pre]:w-full [&_pre]:break-words [&_pre]:whitespace-pre-wrap",
          viewportProps: {
            "aria-label": `${file.path} source`,
            className: "h-96 max-h-96",
          },
        },
      }),
    })),
  );

  return (
    <Tabs
      defaultValue={defaultPath}
      orientation="vertical"
      className="not-prose @container my-6 rounded-none bg-fd-card"
      aria-label={label}
    >
      <div className="grid @min-[40rem]:grid-cols-[13.5rem_minmax(0,1fr)]">
        <div className="min-w-0 border-b @min-[40rem]:border-r @min-[40rem]:border-b-0">
          <div className="flex h-10 items-center justify-between border-b px-3 text-sm">
            <span>Files</span>
            <Badge variant="outline" className="text-muted-foreground">
              {badge}
            </Badge>
          </div>
          <Files className="rounded-none border-0 bg-transparent p-2 font-mono">
            <TabsList
              aria-label={`${label} files`}
              className="flex-col items-stretch gap-0 overflow-visible p-0"
            >
              <FolderEntries node={layout(files.map((file) => file.path))} />
            </TabsList>
          </Files>
        </div>
        <div className="min-w-0">
          {previews.map((preview) => (
            <TabsContent
              key={preview.path}
              value={preview.path}
              className="rounded-none p-0 [&>figure:only-child]:m-0"
            >
              {preview.content}
            </TabsContent>
          ))}
        </div>
      </div>
    </Tabs>
  );
}
