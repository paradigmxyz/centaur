import type { Ctx } from "../centaur";
import { downloadTo, outputPath } from "../_lib/files";

// Declarative Vega-Lite chart rendering through the internal chart-renderer
// service (`POST /render`). Data must be provided inline via `data.values` or
// `datasets`; external data and image URLs are blocked by the renderer.

/** Supported chart output formats. */
export type ChartFormat = "png" | "svg";

/**
 * Declarative Vega-Lite 6 specification.
 *
 * Data must be inline (`data.values` or `datasets` + `data.name`); external `data.url`
 * references are rejected. Dimensions (`width`, `height`) must be between 1 and 1600 pixels.
 */
export interface VegaLiteSpec {
  $schema?: string;
  title?: string | { text: string; subtitle?: string; [field: string]: unknown };
  /** Inline data only (`values` or named `datasets` reference); `url` is rejected. */
  data?: { values: Record<string, unknown>[] } | { name: string };
  datasets?: Record<string, Record<string, unknown>[]>;
  width?: number | "container";
  height?: number | "container";
  mark?: string | { type: string; [field: string]: unknown };
  encoding?: Record<string, unknown>;
  transform?: Record<string, unknown>[];
  layer?: VegaLiteSpec[];
  hconcat?: VegaLiteSpec[];
  vconcat?: VegaLiteSpec[];
  concat?: VegaLiteSpec[];
  facet?: Record<string, unknown>;
  spec?: VegaLiteSpec;
  resolve?: Record<string, unknown>;
  config?: Record<string, unknown>;
  [field: string]: unknown;
}

/** Metadata for a chart written to the sandbox workspace. */
export interface RenderedChart {
  /** Absolute path of the saved image in the sandbox. */
  path: string;
  /** File size in bytes. */
  bytes: number;
  /** Output format (`png` or `svg`). */
  format: ChartFormat;
  /** MIME type (`image/png` or `image/svg+xml`). */
  mime_type: string;
}

/** An inline SVG chart returned directly as text. */
export interface RenderedSvg {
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

function resolveFormat(requested: ChartFormat | undefined, path: string | undefined): ChartFormat {
  if (requested) return requested;
  if (path && path.toLowerCase().endsWith(".svg")) return "svg";
  return "png";
}

function errorMessage(status: number, body: string): string {
  try {
    const parsed = JSON.parse(body);
    if (parsed && typeof parsed.error === "string" && parsed.error.trim()) {
      return `Chart renderer returned HTTP ${status}: ${parsed.error.slice(0, 1000)}`;
    }
  } catch {
    // fall back to raw body
  }
  return `Chart renderer returned HTTP ${status}: ${body.slice(0, 1000)}`;
}

/**
 * Render a declarative Vega-Lite JSON specification to a PNG or SVG file in the workspace.
 *
 * Provide all data inline with `data.values` or `datasets` (up to 50,000 rows; external data
 * and image URLs are rejected). The renderer applies Vega-Lite 6.4 and a default visual theme
 * (`800x450`, light background, colorblind-safe palette) that `spec.config` overrides.
 *
 * `format` defaults to `"svg"` when `path` ends in `.svg`, otherwise `"png"`.
 * `scale` controls PNG resolution (0.1 to 3.0, default `2.0`).
 * `path` defaults to `downloads/chart/chart.<format>`.
 *
 * @requires files
 */
export async function render(
  args: {
    spec: VegaLiteSpec;
    path?: string;
    format?: ChartFormat;
    scale?: number;
  },
  ctx: Ctx,
): Promise<RenderedChart> {
  const format = resolveFormat(args.format, args.path);
  const scale = args.scale ?? 2.0;
  const target = outputPath(args.path, "chart", `chart.${format}`);

  const saved = await downloadTo(ctx, `${baseUrl(ctx)}/render`, target, "Chart renderer", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ spec: args.spec, format, scale }),
  });

  return {
    path: saved.path,
    bytes: saved.bytes,
    format,
    mime_type: format === "svg" ? "image/svg+xml" : "image/png",
  };
}

/**
 * Render a declarative Vega-Lite JSON specification and return the SVG markup directly.
 *
 * Useful when no workspace files capability is available (such as MCP).
 * Provide all data inline with `data.values` or `datasets`; external URLs are rejected.
 */
export async function render_svg(
  args: { spec: VegaLiteSpec },
  ctx: Ctx,
): Promise<RenderedSvg> {
  const res = await ctx.fetch(`${baseUrl(ctx)}/render`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ spec: args.spec, format: "svg", scale: 1.0 }),
  });
  const text = await res.text();
  if (!res.ok) {
    throw new Error(errorMessage(res.status, text));
  }
  return { svg: text };
}
