"use client";

import { Tabs, TabsList, TabsTrigger } from "fumadocs-ui/components/tabs";
import { AppWindow, type LucideIcon, Sparkles, SquareTerminal } from "lucide-react";
import { type ReactNode, useEffect, useState } from "react";

/** Tabs in order, each matched by name to a `<Tab value="...">` child in MDX. */
const PLATFORMS: { name: string; icon: LucideIcon }[] = [
  { name: "Linux and macOS", icon: SquareTerminal },
  { name: "Windows PowerShell", icon: AppWindow },
  { name: "Prompt", icon: Sparkles },
];

const WINDOWS_INDEX = 1;

/** The value fumadocs derives from a `<Tab value="...">` label. */
const tabValue = (name: string) => name.toLowerCase().replace(/\s+/g, "-");

// Server rendering defaults to the first tab; after hydration the effect
// switches to the Windows tab when the user agent names Windows. Tabs takes
// no controlled value, so the key remounts it with the new default.
export function PlatformTabs({ children }: { children: ReactNode }) {
  const [index, setIndex] = useState(0);

  useEffect(() => {
    if (navigator.userAgent.includes("Windows")) {
      setIndex(WINDOWS_INDEX);
    }
  }, []);

  return (
    <Tabs key={index} defaultValue={tabValue(PLATFORMS[index].name)}>
      <TabsList>
        {PLATFORMS.map(({ name, icon: Icon }) => (
          <TabsTrigger key={name} value={tabValue(name)}>
            <Icon aria-hidden="true" />
            {name}
          </TabsTrigger>
        ))}
      </TabsList>
      {children}
    </Tabs>
  );
}
