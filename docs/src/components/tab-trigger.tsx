"use client";

import { TabsTrigger } from "fumadocs-ui/components/tabs";
import { type ComponentProps, useState } from "react";
import { cn } from "@/lib/utils";

/**
 * A fumadocs tab trigger with the focus style shared by every tab list: no outline, and an
 * inset ring on keyboard focus. The ring sits inside the trigger, so the horizontally
 * scrolling list does not clip it.
 *
 * The Radix trigger calls `focus()` on mouse down, which the browser counts as
 * `:focus-visible`. `data-pointer` marks focus that came from a pointer, and the ring skips it
 * until the next key press or blur.
 */
export function TabTrigger({
  className,
  onPointerDown,
  onKeyDown,
  onBlur,
  ...props
}: ComponentProps<typeof TabsTrigger>) {
  const [pointer, setPointer] = useState(false);
  return (
    <TabsTrigger
      data-pointer={pointer || undefined}
      className={cn(
        "-mx-1 rounded-t-sm px-1 outline-hidden focus-visible:not-data-pointer:ring-2 focus-visible:not-data-pointer:ring-inset focus-visible:not-data-pointer:ring-fd-ring",
        className,
      )}
      onPointerDown={(event) => {
        setPointer(true);
        onPointerDown?.(event);
      }}
      onKeyDown={(event) => {
        setPointer(false);
        onKeyDown?.(event);
      }}
      onBlur={(event) => {
        setPointer(false);
        onBlur?.(event);
      }}
      {...props}
    />
  );
}
