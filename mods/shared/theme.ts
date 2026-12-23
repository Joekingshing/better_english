import { theme } from "herdr";

export type HexColor = `#${string}`;

export interface HerdrThemeColors {
  background: HexColor;
  surface: HexColor;
  canvas: HexColor;
  chrome: HexColor;
  popover: HexColor;
  raised: HexColor;
  hover: HexColor;
  selected: HexColor;
  border: HexColor;
  input: HexColor;
  foreground: HexColor;
  muted: HexColor;
  dim: HexColor;
  accent: HexColor;
  accent_foreground: HexColor;
  solid: HexColor;
  solid_foreground: HexColor;
  selection: HexColor;
  working: HexColor;
  blocked: HexColor;
  done: HexColor;
  idle: HexColor;
  unknown: HexColor;
  ansi1: HexColor;
  ansi2: HexColor;
  ansi3: HexColor;
}

/**
 * Herdr's `theme()` returns `#rrggbb` / `#rrggbbaa` color strings keyed by
 * semantic token name, typed as `Record<string, string>` in `herdr.d.ts`,
 * whereas `gpui-kit.d.ts` requires template literal `` `#${string}` ``.
 */
export function herdrTheme(): HerdrThemeColors {
  return theme() as unknown as HerdrThemeColors;
}
