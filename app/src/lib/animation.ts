import { hexToRgb, rgbToHex, type AnimSpec } from "#lib/types.ts";

export const EFFECTS = ["off", "solid", "breathe", "rainbow", "chase", "sparkle", "flash", "gradient", "progress", "dual_progress"];
// "keyframes" needs its stop editor, so it's only offered where one exists.
export const EDITOR_EFFECTS = [...EFFECTS, "keyframes"];
export const TWO_COLOR_EFFECTS = new Set(["flash", "gradient", "progress", "dual_progress"]);
export const COLOR_EFFECTS = new Set(["solid", "breathe", "chase", "sparkle", "flash", "gradient", "progress", "dual_progress"]);
export const SPEED_LABELS: Record<string, string> = {
  breathe: "Breath rate",
  rainbow: "Scroll speed",
  chase: "Speed",
  sparkle: "Twinkle speed",
  flash: "Blink rate",
  gradient: "Rotation speed",
  keyframes: "Loop speed",
};

// Manual control and the library use the same form units and wire format.
// Keep values unrounded until display so renaming an effect preserves its levels.
export function animationDraft(spec?: AnimSpec) {
  const effect = spec?.effect ?? "solid";
  const color = spec ? rgbToHex(spec.color) : "#0050ff";
  const fallback = effect === "dual_progress" ? color : effect === "progress" ? "#1e1e1e" : "#000000";
  return {
    effect,
    color,
    color2: spec?.color2 ? rgbToHex(spec.color2) : fallback,
    speed: spec?.speed ?? 0.5,
    levelPct: (spec?.level ?? 1) * 100,
    // Unset gauges sweep in library thumbnails. Explicit zero is a fixed empty bar.
    progressPct: !spec ? 50 : spec.progress == null ? null : spec.progress * 100,
    progress2Pct: !spec ? 50 : spec.progress2 == null ? null : spec.progress2 * 100,
    keyframes: (spec?.keyframes ?? []).map(rgbToHex),
  };
}

export type AnimationDraft = ReturnType<typeof animationDraft>;

export function animationSpec(draft: AnimationDraft): AnimSpec {
  const { effect, color, color2, speed, levelPct, progressPct, progress2Pct, keyframes } = draft;
  return {
    effect,
    color: hexToRgb(color),
    color2: TWO_COLOR_EFFECTS.has(effect) ? hexToRgb(color2) : null,
    speed,
    level: levelPct / 100,
    progress: (effect === "progress" || effect === "dual_progress") && progressPct != null ? progressPct / 100 : null,
    progress2: effect === "dual_progress" && progress2Pct != null ? progress2Pct / 100 : null,
    keyframes: effect === "keyframes" ? keyframes.map(hexToRgb) : null,
  };
}
