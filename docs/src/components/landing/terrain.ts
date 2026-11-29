import { CubicBezierCurve, MathUtils, Vector2 } from "three";
import { ImprovedNoise } from "three/addons/math/ImprovedNoise.js";

export const STOP_SPACING = 22;
const noise = new ImprovedNoise();

export type RoadStop = { across: number; lift: number };

export function viewHeight(width: number) {
  return width < 768 ? 24 : 27;
}

export function roadElevation(progress: number) {
  return -2.3 + progress * 2.85 + 0.34 * Math.sin(progress * 1.65);
}

export function buildRoad(stops: readonly RoadStop[], compact: boolean) {
  const last = stops.length - 1;
  const reach = compact ? 1.4 : 6.2;
  const handle = (index: number) => (index % 2 === 0 ? -reach : reach);
  const point = (index: number) => {
    const across =
      index < 0
        ? stops[0].across - handle(0)
        : index > last
          ? stops[last].across + handle(last)
          : stops[index].across;
    return new Vector2(across, -index * STOP_SPACING);
  };
  const curves = Array.from({ length: last + 4 }, (_, offset) => {
    const index = offset - 2;
    const start = point(index);
    const end = point(index + 1);
    return new CubicBezierCurve(
      start,
      new Vector2(start.x + handle(index), start.y - STOP_SPACING / 3),
      new Vector2(end.x - handle(index + 1), end.y + STOP_SPACING / 3),
      end,
    );
  });

  return (progress: number, target: Vector2) => {
    const segment = MathUtils.clamp(Math.floor(progress), -2, last + 1);
    return curves[segment + 2].getPoint(MathUtils.clamp(progress - segment, 0, 1), target);
  };
}

function mountainRelief(x: number, z: number, ascent: number) {
  const warp = x + 4.6 * noise.noise(x * 0.049, z * 0.064, 8);
  const ridge = z + 3.3 * noise.noise(x * 0.11, z * 0.053, 12);
  const east = Math.exp(-(((warp - 12 - 4 * Math.sin(ridge * 0.086)) / 8.3) ** 2));
  const west = Math.exp(-(((warp + 14 + 3.8 * Math.cos(ridge * 0.097)) / 9.2) ** 2));
  const eastCrest = 4.4 + 5.8 * (0.5 + 0.5 * Math.sin(ridge * 0.19 + 0.9)) ** 2;
  const westCrest = 4.8 + 6.2 * (0.5 + 0.5 * Math.cos(ridge * 0.16 + 2.6)) ** 2;
  const highlands = (east * eastCrest + west * westCrest) * (0.76 + ascent * 0.36);
  const texture =
    2.8 * noise.noise(x * 0.115, z * 0.107, 3) +
    1.05 * noise.noise(x * 0.235, z * 0.212, 16) +
    0.32 * noise.noise(x * 0.46, z * 0.45, 24) +
    0.1 * noise.noise(x * 0.89, z * 0.81, 42);

  return highlands + texture * (0.8 + 0.48 * Math.max(east, west)) - 0.7;
}

export function traceWidth(progress: number) {
  return 0.17 + 2.75 * Math.abs(Math.cos(progress * Math.PI)) ** 1.65;
}

export function terrainHeight(lastStop: number, road: ReturnType<typeof buildRoad>) {
  const route = new Vector2();

  return (across: number, along: number) => {
    const progress = -along / STOP_SPACING;
    const center = road(progress, route).x;
    const ascent = MathUtils.clamp(progress / lastStop, 0, 1);

    return (
      roadElevation(progress) +
      MathUtils.smoothstep(Math.abs(across - center), 0.06, 6.7) *
        mountainRelief(across, along, ascent)
    );
  };
}
