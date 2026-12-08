import { buttonVariants } from "fumadocs-ui/components/ui/button";
import type { BaseLayoutProps } from "fumadocs-ui/layouts/shared";

import {
  ThemeTogglerButton,
  type ThemeTogglerButtonProps,
} from "@/components/animate-ui/components/buttons/theme-toggler";
import { Logo } from "@/components/logo";
import { cn } from "@/lib/utils";

type LinkItems = NonNullable<BaseLayoutProps["links"]>;
type ThemeSwitch = NonNullable<BaseLayoutProps["themeSwitch"]>;

const globalLink: LinkItems[number] = { text: "Global", url: "/global", active: "nested-url" };

/**
 * Link items of the docs layout: none.
 *
 * DocsLayout lists link items in the sidebar above the page tree, and takes the same set as
 * the home mobile menu (`on: "menu" | "all"`), so `on` cannot drop an item from the sidebar
 * alone. Install and Docs repeat page tree entries there. Global leaves the docs, so the
 * `[Global](/global)` link entry in `content/docs/meta.json` lists it after the page tree, as
 * the last sidebar item.
 */
export const docsLinks: LinkItems = [];

/**
 * Replaces fumadocs' built-in switch with the animate-ui one, which wipes the new theme across
 * the page via a View Transition. Fumadocs renders a custom component as given and passes it no
 * class of its own, so each placement styles it here.
 */
function themeSwitch(props: ThemeTogglerButtonProps): ThemeSwitch {
  return {
    component: (
      <ThemeTogglerButton direction="ltr" modes={["light", "dark", "system"]} {...props} />
    ),
  };
}

/**
 * Theme switch of the docs layout.
 *
 * The sidebar sets it beside the GitHub link, which fumadocs draws as a ghost `icon-sm` button,
 * padded to `p-2` in the mobile drawer. The toggle takes the same fumadocs classes, the same
 * drawer padding, and an 18px icon to match, so both share one size, hover and focus ring.
 */
export const docsThemeSwitch = themeSwitch({
  variant: null,
  size: null,
  className: cn(
    buttonVariants({ variant: "ghost", size: "icon-sm" }),
    "in-[#nd-sidebar-mobile]:p-2 [&_svg:not([class*='size-'])]:size-4.5",
  ),
});

/**
 * Shared layout configuration.
 *
 * Layouts can still be customised individually from:
 * Home Layout: app/(home)/layout.tsx
 * Docs Layout: app/docs/layout.tsx
 */
export function baseOptions(): BaseLayoutProps {
  return {
    githubUrl: "https://github.com/volarized/rift",
    nav: {
      title: (
        // Own the wordmark weight here: home and docs links inherit different weights.
        <span className="flex items-center justify-items-center gap-2 font-mono text-[15px] font-medium leading-none tracking-[0.04em]">
          <Logo stitches={40} strokeWidth={0.5} className="h-8 w-auto text-primary-text" />
          <span className="text-foreground">rift</span>
        </span>
      ),
      transparentMode: "top",
    },
    themeSwitch: themeSwitch({
      variant: "outline",
      size: "sm",
      className: "text-muted-foreground",
    }),
    links: [
      // A shortcut into the docs section: Docs alone carries the active state there.
      { text: "Install", url: "/docs/installation", active: "none" },
      { text: "Docs", url: "/docs", active: "nested-url" },
      globalLink,
    ],
  };
}
