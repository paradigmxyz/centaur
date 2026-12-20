import type { Ctx } from "../centaur";
import { downloadTo, outputPath } from "../_lib/files";

// LaTeX math rendering through the internal chart-renderer service
// (`POST /render/latex`). Renders math expressions (including multiline
// environments like align, gather, cases, and matrices) using STIX Two Math.

/** Supported math image output formats. */
export type MathFormat = "png" | "svg";

/** Metadata for a rendered LaTeX image written to the sandbox workspace. */
export interface RenderedMath {
  /** Absolute path of the saved image in the sandbox. */
  path: string;
  /** File size in bytes. */
  bytes: number;
  /** Output format (`png` or `svg`). */
  format: MathFormat;
  /** MIME type (`image/png` or `image/svg+xml`). */
  mime_type: string;
}

/** An inline SVG equation returned directly as text. */
export interface RenderedMathSvg {
  /** Rendered SVG markup. */
  svg: string;
}

function baseUrl(ctx: Ctx): string {
  const url = (ctx.env.CHART_RENDERER_URL ?? "").trim().replace(/\/+$/, "");
  if (!url) {
    throw new Error(
      "CHART_RENDERER_URL is not set; enable chartRenderer in the deployment or set CHART_RENDERER_URL",
    );
  }
  return url;
}

function resolveFormat(requested: MathFormat | undefined, path: string | undefined): MathFormat {
  if (requested) return requested;
  if (path && path.toLowerCase().endsWith(".svg")) return "svg";
  return "png";
}

function errorMessage(status: number, body: string): string {
  try {
    const parsed = JSON.parse(body);
    if (parsed && typeof parsed.error === "string" && parsed.error.trim()) {
      return `Math renderer returned HTTP ${status}: ${parsed.error.slice(0, 1000)}`;
    }
  } catch {
    // fall back to raw body
  }
  return `Math renderer returned HTTP ${status}: ${body.slice(0, 1000)}`;
}

function buildPayload(args: {
  latex: string;
  format: MathFormat;
  scale: number;
  display?: boolean;
  font_size?: number;
  color?: string;
  background?: string;
  padding?: number;
}): Record<string, unknown> {
  const payload: Record<string, unknown> = {
    latex: args.latex,
    format: args.format,
    scale: args.scale,
  };
  if (args.display !== undefined) payload.display = args.display;
  if (args.font_size !== undefined) payload.font_size = args.font_size;
  if (args.color !== undefined) payload.color = args.color;
  if (args.background !== undefined) payload.background = args.background;
  if (args.padding !== undefined) payload.padding = args.padding;
  return payload;
}

/**
 * Render a LaTeX math expression to a PNG or SVG file in the workspace.
 *
 * Accepts raw math mode (e.g. `\frac{\sqrt{\pi}}{2}`) or delimited math (`$$...$$`, `\[...\]`,
 * `\(...\)`, `$...$`), including AMS environments (`align`, `gather`, `cases`, `pmatrix`).
 *
 * `format` defaults to `"svg"` when `path` ends in `.svg`, otherwise `"png"`.
 * `scale` controls PNG resolution (0.1 to 3.0, default `2.0`).
 * `display` toggles display vs inline math style (default `true`).
 * `font_size` sets em size in points (6 to 144, default `24`).
 * `color` sets text fill as a hex color (default `"#111827"`).
 * `background` sets canvas fill as a hex color or `"transparent"` (default `"#F8F9FA"`).
 * `padding` sets margin around the equation in points (0 to 128, default `16`).
 * `path` defaults to `downloads/math/equation.<format>`.
 *
 * @requires files
 */
export async function render(
  args: {
    latex: string;
    path?: string;
    format?: MathFormat;
    scale?: number;
    display?: boolean;
    font_size?: number;
    color?: string;
    background?: string;
    padding?: number;
  },
  ctx: Ctx,
): Promise<RenderedMath> {
  const format = resolveFormat(args.format, args.path);
  const scale = args.scale ?? 2.0;
  const target = outputPath(args.path, "math", `equation.${format}`);

  const saved = await downloadTo(ctx, `${baseUrl(ctx)}/render/latex`, target, "Math renderer", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(
      buildPayload({
        latex: args.latex,
        format,
        scale,
        display: args.display,
        font_size: args.font_size,
        color: args.color,
        background: args.background,
        padding: args.padding,
      }),
    ),
  });

  return {
    path: saved.path,
    bytes: saved.bytes,
    format,
    mime_type: format === "svg" ? "image/svg+xml" : "image/png",
  };
}

/**
 * Render a LaTeX math expression and return the SVG markup directly.
 *
 * Useful when no workspace files capability is available (such as MCP).
 * Accepts the same `display`, `font_size`, `color`, `background`, and `padding` options as `render`.
 */
export async function render_svg(
  args: {
    latex: string;
    display?: boolean;
    font_size?: number;
    color?: string;
    background?: string;
    padding?: number;
  },
  ctx: Ctx,
): Promise<RenderedMathSvg> {
  const res = await ctx.fetch(`${baseUrl(ctx)}/render/latex`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(
      buildPayload({
        latex: args.latex,
        format: "svg",
        scale: 1.0,
        display: args.display,
        font_size: args.font_size,
        color: args.color,
        background: args.background,
        padding: args.padding,
      }),
    ),
  });
  const text = await res.text();
  if (!res.ok) {
    throw new Error(errorMessage(res.status, text));
  }
  return { svg: text };
}
