import { DocsLayout } from "fumadocs-ui/layouts/docs";
import { baseOptions, docsLinks, docsThemeSwitch } from "@/lib/layout.shared";
import { source } from "@/lib/source";

export default function Layout({ children }: LayoutProps<"/docs">) {
  return (
    <DocsLayout
      tree={source.pageTree}
      {...baseOptions()}
      links={docsLinks}
      themeSwitch={docsThemeSwitch}
      sidebar={{ tabs: false }}
    >
      {children}
    </DocsLayout>
  );
}
