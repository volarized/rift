"use client";

import { useHomeLayout } from "fumadocs-ui/layouts/home";
import { Header } from "fumadocs-ui/layouts/home/slots/header";
import { LinkItem } from "fumadocs-ui/layouts/shared";
import { usePathname } from "next/navigation";
import { type ComponentProps, type ReactNode, useEffect, useRef, useState } from "react";
import { Logo } from "@/components/logo";

function LandingHeader() {
  const { navItems, slots } = useHomeLayout();
  const header = useRef<HTMLElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const [mode, setMode] = useState<"closed" | "preview" | "pinned">("closed");
  const open = mode !== "closed";

  useEffect(() => {
    if (!open) return;
    function dismiss(event: PointerEvent | FocusEvent) {
      if (event.target instanceof Node && !header.current?.contains(event.target))
        setMode("closed");
    }
    function handleEscape(event: KeyboardEvent) {
      if (event.key !== "Escape") return;
      if (header.current?.contains(document.activeElement)) trigger.current?.focus();
      setMode("closed");
    }
    document.addEventListener("pointerdown", dismiss);
    document.addEventListener("focusin", dismiss);
    document.addEventListener("keydown", handleEscape);
    return () => {
      document.removeEventListener("pointerdown", dismiss);
      document.removeEventListener("focusin", dismiss);
      document.removeEventListener("keydown", handleEscape);
    };
  }, [open]);

  return (
    <header
      ref={header}
      className="landing-header"
      onPointerLeave={() => {
        if (mode === "preview" && !header.current?.querySelector(":focus-visible"))
          setMode("closed");
      }}
    >
      <button
        ref={trigger}
        type="button"
        className="landing-trigger"
        aria-label="Rift navigation"
        aria-controls="landing-nav"
        aria-expanded={open}
        onPointerEnter={(event) => {
          if (event.pointerType === "mouse" && !open) setMode("preview");
        }}
        onFocus={(event) => {
          if (event.currentTarget.matches(":focus-visible") && !open) setMode("preview");
        }}
        onClick={() => setMode(mode === "pinned" ? "closed" : "pinned")}
      />
      <nav id="landing-nav" aria-label="Main navigation" inert={!open}>
        <div className="landing-links">
          {navItems.map((item) => {
            if (item.type === "custom" || item.type === "menu") return null;
            const icon = item.type === "icon";
            return (
              <LinkItem
                key={item.url}
                item={item}
                aria-label={icon ? item.label : undefined}
                onClick={() => setMode("closed")}
              >
                {icon ? item.icon : item.text}
              </LinkItem>
            );
          })}
          {slots.themeSwitch && <slots.themeSwitch />}
        </div>
      </nav>
    </header>
  );
}

export function HomeHeader(props: ComponentProps<"header">) {
  return usePathname() === "/" ? <LandingHeader /> : <Header {...props} />;
}

export function HomeFooter({ children }: { children: ReactNode }) {
  if (usePathname() !== "/") return <footer className="border-t border-border">{children}</footer>;
  return (
    <footer className="landing-footer">
      <a href="#overview" aria-label="Rift, back to top" className="landing-signature">
        <Logo aria-hidden="true" stitches={10} strokeWidth={2.2} />
      </a>
      {children}
    </footer>
  );
}
