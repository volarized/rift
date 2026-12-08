"use client";

import { Tabs, TabsList } from "fumadocs-ui/components/tabs";
import type { ComponentProps } from "react";
import { TabTrigger } from "@/components/tab-trigger";

/** The value fumadocs derives from a `<Tab value="...">` label. */
const tabValue = (name: string) => name.toLowerCase().replace(/\s+/g, "-");

/**
 * The MDX `<Tabs items={[...]}>` with the shared `TabTrigger`, so a plain tab list takes the
 * same focus style as the platform and agent tabs: the underline on a tap or click, the ring
 * on keyboard focus only. Each `<Tab>` child names its `value`, matched to an item by name.
 */
export function ItemTabs({
  items,
  label,
  defaultIndex = 0,
  defaultValue = items ? tabValue(items[defaultIndex]) : undefined,
  children,
  ...props
}: ComponentProps<typeof Tabs>) {
  return (
    <Tabs defaultValue={defaultValue} {...props}>
      {items && (
        <TabsList>
          {label && <span className="my-auto me-auto text-sm font-medium">{label}</span>}
          {items.map((item) => (
            <TabTrigger key={item} value={tabValue(item)}>
              {item}
            </TabTrigger>
          ))}
        </TabsList>
      )}
      {children}
    </Tabs>
  );
}
