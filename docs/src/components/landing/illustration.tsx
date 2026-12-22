"use client";

import { useEffect, useRef } from "react";

type Shape = "rift" | "dependencies" | "mcp";

const figures = {
  context: "tank.bin",
  "language-providers": "head.bin",
};
type Motif = Shape | keyof typeof figures;
type Figure = { name: keyof typeof figures; points: Uint8Array };

const particleColor = "#ff6647";
const linkSamples = 144;

function drawLinks(
  ctx: CanvasRenderingContext2D,
  points: number[],
  cursor: { x: number; y: number },
  opacity: number,
) {
  const { width, height } = ctx.canvas;
  const rect = ctx.canvas.getBoundingClientRect();
  const scale = width / rect.width;
  const x = (cursor.x - rect.left) * scale;
  const y = (cursor.y - rect.top) * (height / rect.height);
  const reach = Math.min(230 * scale, Math.min(width, height) * 0.31);

  ctx.save();
  ctx.strokeStyle = particleColor;
  ctx.lineWidth = 0.85 * scale;
  ctx.lineCap = "round";
  for (let i = 0; i < points.length; i += 2) {
    const dx = points[i] - x;
    const dy = points[i + 1] - y;
    const proximity = 1 - (dx * dx + dy * dy) / (reach * reach);
    if (proximity <= 0) continue;
    ctx.globalAlpha = 0.65 * opacity * proximity ** 2;
    ctx.beginPath();
    ctx.moveTo(x, y);
    ctx.lineTo(points[i], points[i + 1]);
    ctx.stroke();
  }
  ctx.restore();
}

const tau = 2 * Math.PI;
const motionRate = 0.35;
const triangle = [
  [-0.5, -0.433],
  [0.5, -0.433],
  [0, 0.433],
];

function sample(name: Shape, u: number, v: number, time: number) {
  const phase = tau * v;
  if (name === "dependencies") {
    const side = u < 0.5 ? -1 : 1;
    const angle = tau * u + time * 0.12;
    const a = 0.31 * Math.cos(phase);
    const b = 0.17 * Math.sin(phase);
    return [
      side * 0.17 + a * Math.cos(angle) - b * Math.sin(angle),
      a * Math.sin(angle) + b * Math.cos(angle),
    ];
  }

  const edge = Math.floor(v * 3);
  const t = v * 3 - edge;
  // The parabolic outline and the interior strings meet the next side
  // in opposite directions. Keep both paths continuous at the vertices.
  const outline = u < 0.14;
  const side = name === "rift" && !outline ? 2 - edge : edge;
  const a = triangle[side];
  const b = triangle[(side + 1) % 3];
  const c = triangle[(side + 2) % 3];
  if (name === "mcp") {
    const angle = u * 1.65 + 0.25 * Math.sin(time * 0.6);
    const x = (a[0] + (b[0] - a[0]) * t) * (1 - u * 0.84);
    const y = (a[1] + (b[1] - a[1]) * t + 0.144) * (1 - u * 0.84);
    return [x * Math.cos(angle) - y * Math.sin(angle), x * Math.sin(angle) + y * Math.cos(angle)];
  }
  // Keep a small stream on the parabolic envelope of the strings.
  const strand = outline ? 1 - t : (u - 0.14) / 0.86;
  const left = strand * (1 - t);
  const right = (1 - strand) * t;
  return [
    a[0] + (b[0] - a[0]) * left + (c[0] - a[0]) * right,
    a[1] + (b[1] - a[1]) * left + (c[1] - a[1]) * right,
  ];
}

// One byte per source pixel. The high bit selects the turret, the rest
// give the number of dots. Cache the still dots and animate a small subset.
function tank(ctx: CanvasRenderingContext2D, pixels: Uint8Array) {
  const { width, height } = ctx.canvas;
  const unit = Math.min(width / 446, height / 252) * 0.94;
  const left = (width - 446 * unit) / 2;
  const top = (height - 252 * unit) / 2;

  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  const ink = canvas.getContext("2d");
  if (!ink) return () => {};
  ink.fillStyle = particleColor;
  const moving: { x: number; y: number; r: number; phase: number }[] = [];
  let batch = 0;
  for (let i = 0; i < pixels.length; i++) {
    const count = pixels[i] & 127;
    for (let j = 0; j < count; j++) {
      const x = left + ((i % 446) + Math.random()) * unit;
      const y = top + (Math.floor(i / 446) + Math.random()) * unit;
      const r = (0.32 + Math.random() * 0.12) * unit;
      if (Math.random() < 0.07) {
        moving.push({ x, y, r, phase: Math.random() * tau });
        continue;
      }
      ink.moveTo(x + r, y);
      ink.arc(x, y, r, 0, tau);
      if (++batch === 256) {
        ink.fill();
        ink.beginPath();
        batch = 0;
      }
    }
  }
  ink.fill();

  ctx.fillStyle = particleColor;
  const stride = Math.max(1, Math.ceil(moving.length / linkSamples));
  return (time: number, links?: number[]) => {
    ctx.clearRect(0, 0, width, height);
    ctx.drawImage(canvas, 0, 0);
    ctx.beginPath();
    for (let i = 0; i < moving.length; i++) {
      const dot = moving[i];
      const angle = dot.phase + time * 2;
      const x = dot.x + unit * Math.cos(angle);
      const y = dot.y + unit * Math.sin(angle);
      if (links && i % stride === 0) links.push(x, y);
      const r = dot.r * (1.2 + 0.5 * Math.sin(angle + time));
      ctx.moveTo(x + r, y);
      ctx.arc(x, y, r, 0, tau);
    }
    ctx.fill();
  };
}

function field(ctx: CanvasRenderingContext2D, motif: Shape | Figure, scale: number) {
  const { width, height } = ctx.canvas;
  const figure = typeof motif !== "string";
  if (figure && motif.name === "context") return tank(ctx, motif.points);
  // Portrait dots use pairs of bytes on a normalized 256 by 256 grid.
  const aspect = 303 / 427;
  const size = figure ? Math.min(width / aspect, height) * 0.94 : Math.min(width, height) * 0.74;
  const diameter = size / scale;
  const count = figure ? motif.points.length / 2 : Math.min(28000, Math.round(diameter * 46));
  const baseRadius = figure ? size / 920 : scale * Math.max(0.42, diameter / 1100);
  const particles = Array.from({ length: count }, (_, i) => {
    return {
      u: figure ? ((motif.points[2 * i] + Math.random()) / 256 - 0.5) * aspect : Math.random(),
      start: figure ? (motif.points[2 * i + 1] + Math.random()) / 256 - 0.5 : Math.random(),
      speed: 0.009 + Math.random() * 0.019,
      drift: figure ? 0.48 * Math.random() ** 30 : Math.random() ** 7,
      phase: Math.random() * tau,
      radius:
        baseRadius * (figure ? 0.78 + Math.random() * 0.34 : 0.64 + Math.random() ** 2 * 0.74),
    };
  });

  ctx.fillStyle = particleColor;

  const stride = Math.max(1, Math.ceil(count / linkSamples));
  return (time: number, links?: number[]) => {
    ctx.clearRect(0, 0, width, height);
    const batch = 256;
    for (let first = 0; first < count; first += batch) {
      ctx.beginPath();
      const end = Math.min(first + batch, count);
      for (let i = first; i < end; i++) {
        const { u, start, speed, drift, phase, radius } = particles[i];
        const [x, y] = figure ? [u, start] : sample(motif, u, (start + time * speed) % 1, time);
        const pulse = Math.sin(time * 0.78 - 4 * x + 3 * y);
        const spread = (figure ? 0.00045 : 0.00075) + drift * (0.016 + 0.009 * pulse);
        const angle = phase + 0.42 * time + pulse;
        const px = width / 2 + size * (x + spread * Math.cos(angle));
        const py = height / 2 + size * (y + spread * Math.sin(angle));
        if (links && i % stride === 0) links.push(px, py);
        const r = radius * (1 + 0.14 * Math.sin(time * 1.4 + phase));
        ctx.moveTo(px + r, py);
        ctx.arc(px, py, r, 0, tau);
      }
      ctx.fill();
    }
  };
}

export function Illustration({ name }: { name: Motif }) {
  const canvas = useRef<HTMLCanvasElement>(null);
  useEffect(() => {
    const element = canvas.current;
    const ctx = element?.getContext("2d");
    if (!element || !ctx) return;
    const reduced = window.matchMedia("(prefers-reduced-motion: reduce)");
    let paint: ReturnType<typeof field> | undefined;
    let visible = false;
    let frame = 0;
    let last = 0;
    let time = 0;
    const cursor = { x: 0, y: 0 };
    const links: number[] = [];
    let hovering = false;
    let opacity = 0;

    function render() {
      if (!paint || !ctx) return;
      links.length = 0;
      paint(time, opacity > 0 ? links : undefined);
      if (links.length) drawLinks(ctx, links, cursor, opacity);
    }

    function tick(now: number) {
      if (now - last >= 1000 / 60 - 1) {
        const elapsed = Math.min(now - last, 60);
        time += (elapsed / 1000) * motionRate;
        opacity = hovering
          ? Math.min(1, opacity + elapsed / 160)
          : Math.max(0, opacity - elapsed / 240);
        last = now;
        render();
      }
      frame = requestAnimationFrame(tick);
    }
    function refresh() {
      cancelAnimationFrame(frame);
      if (!visible || !paint) return;
      if (reduced.matches) opacity = hovering ? 1 : 0;
      render();
      if (!reduced.matches) frame = requestAnimationFrame(tick);
    }
    function track(event: PointerEvent) {
      if (event.pointerType !== "mouse") return;
      cursor.x = event.clientX;
      cursor.y = event.clientY;
      hovering = true;
      if (reduced.matches) refresh();
    }
    function leave() {
      hovering = false;
      if (reduced.matches) refresh();
    }
    let motif: Shape | Figure | undefined;
    const resizeCanvas = () => {
      if (!motif) return;
      const { clientWidth: width, clientHeight: height } = element;
      if (!width || !height) return;
      const scale = Math.min(window.devicePixelRatio, 2, 1800 / Math.max(width, height));
      element.width = Math.max(1, Math.round(width * scale));
      element.height = Math.max(1, Math.round(height * scale));
      paint = field(ctx, motif, scale);
      refresh();
    };
    const resize = new ResizeObserver(resizeCanvas);
    const controller = new AbortController();
    const { signal } = controller;
    element.addEventListener("pointerenter", track, { signal });
    element.addEventListener("pointermove", track, { signal });
    element.addEventListener("pointerleave", leave, { signal });
    element.addEventListener("pointercancel", leave, { signal });
    window.addEventListener("blur", leave, { signal });
    if (name === "context" || name === "language-providers") {
      fetch(`${process.env.NEXT_PUBLIC_BASE_PATH ?? ""}/landing/${figures[name]}`, {
        signal: controller.signal,
      })
        .then((response) => {
          if (!response.ok) throw new Error(`Figure unavailable (${response.status})`);
          return response.arrayBuffer();
        })
        .then((buffer) => {
          motif = { name, points: new Uint8Array(buffer) };
          resizeCanvas();
        })
        .catch((error) => {
          if (!controller.signal.aborted) console.error(error);
        });
    } else {
      motif = name;
    }
    const visibility = new IntersectionObserver(([entry]) => {
      visible = entry.isIntersecting;
      refresh();
    });
    resize.observe(element);
    visibility.observe(element);
    reduced.addEventListener("change", refresh);
    return () => {
      cancelAnimationFrame(frame);
      controller.abort();
      resize.disconnect();
      visibility.disconnect();
      reduced.removeEventListener("change", refresh);
    };
  }, [name]);

  return <canvas className="landing-particles" ref={canvas} />;
}
