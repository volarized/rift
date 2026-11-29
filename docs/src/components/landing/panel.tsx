"use client";

import { ListIcon } from "@phosphor-icons/react/dist/ssr";
import { animated, easings, useSpring } from "@react-spring/web";
import { useHomeLayout } from "fumadocs-ui/layouts/home";
import { Header } from "fumadocs-ui/layouts/home/slots/header";
import { LinkItem } from "fumadocs-ui/layouts/shared";
import { usePathname } from "next/navigation";
import { type ComponentProps, type ReactElement, type ReactNode, useEffect, useRef } from "react";
import { buttonVariants } from "@/components/ui/button";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { cn } from "@/lib/utils";

export function LandingPanel({ children, className }: { children: ReactNode; className?: string }) {
  const panel = useRef<HTMLDivElement>(null);
  const [{ extent, opacity }, api] = useSpring(() => ({ extent: 1, opacity: 1 }));

  useEffect(() => {
    const element = panel.current;
    const preference = window.matchMedia("(prefers-reduced-motion: reduce)");
    if (!element || preference.matches || !window.IntersectionObserver) return;

    api.set({ extent: 0, opacity: 0 });
    const observer = new IntersectionObserver(
      ([entry]) => {
        if (!entry.isIntersecting) return;

        observer.disconnect();
        void api.start({
          to: async (next) => {
            await next({ extent: 1, config: { duration: 430, easing: easings.easeOutCubic } });
            await next({ opacity: 1, config: { tension: 190, friction: 24, clamp: true } });
          },
        });
      },
      { threshold: 0.16 },
    );
    observer.observe(element);

    const finish = () => {
      observer.disconnect();
      api.stop();
      api.set({ extent: 1, opacity: 1 });
    };

    element.addEventListener("focusin", finish, { once: true });
    preference.addEventListener("change", finish, { once: true });
    return () => {
      element.removeEventListener("focusin", finish);
      preference.removeEventListener("change", finish);
      finish();
    };
  }, [api]);

  const size = extent.to((value) => `calc(${value * 100}% + ${(1 - value) * 18}px)`);

  return (
    <div ref={panel} className={cn("landing-panel", className)}>
      <animated.div
        className="landing-panel__frame"
        aria-hidden="true"
        style={{ width: size, height: size }}
      />
      <animated.div className="landing-panel__content" style={{ opacity }}>
        {children}
      </animated.div>
    </div>
  );
}

function HomeNavLinks({ mobile = false }: { mobile?: boolean }) {
  const { navItems, menuItems, slots } = useHomeLayout();
  const items = mobile ? menuItems : navItems;
  const links: ReactElement[] = [];
  const icons: ReactElement[] = [];

  for (const item of items) {
    if (item.type === "custom" || item.type === "menu") continue;

    const icon = item.type === "icon";
    const link = (
      <LinkItem
        key={item.url}
        item={item}
        aria-label={icon ? item.label : undefined}
        className="landing-header__link [&_svg]:size-5"
      >
        {icon ? item.icon : item.text}
      </LinkItem>
    );
    (icon ? icons : links).push(link);
  }

  const controls = (
    <>
      {icons}
      {slots.themeSwitch && <slots.themeSwitch />}
    </>
  );

  if (mobile) {
    return (
      <nav aria-label="Mobile navigation">
        <ul className="landing-header__menu-list">
          {links.map((link) => (
            <li key={link.key}>{link}</li>
          ))}
          <li className="landing-header__menu-actions">{controls}</li>
        </ul>
      </nav>
    );
  }

  return (
    <>
      {links}
      {controls}
    </>
  );
}

export function HomeHeader(props: ComponentProps<"header">) {
  const pathname = usePathname();
  const { slots } = useHomeLayout();

  if (pathname !== "/") return <Header {...props} />;

  return (
    <header {...props} className={cn("landing-header", props.className)}>
      <nav aria-label="Main navigation" className="landing-header__bar">
        {slots.navTitle && <slots.navTitle className="landing-header__brand" />}
        <div className="landing-header__desktop">
          <HomeNavLinks />
        </div>
        <div className="landing-header__mobile">
          <Popover>
            <PopoverTrigger
              aria-label="Toggle menu"
              className={buttonVariants({
                variant: "outline",
                size: "icon-lg",
                className: "size-11",
              })}
            >
              <ListIcon className="size-5" />
            </PopoverTrigger>
            <PopoverContent align="end" aria-label="Navigation" className="landing-header__menu">
              <HomeNavLinks mobile />
            </PopoverContent>
          </Popover>
        </div>
      </nav>
    </header>
  );
}

export function HomeFooter({ children }: { children: ReactNode }) {
  const pathname = usePathname();

  if (pathname !== "/") return children;

  return <LandingPanel className="landing-footer">{children}</LandingPanel>;
}
