import type { Ctx } from "../centaur";
import { requireFiles } from "../_lib/files";

// Local PDF metadata and plain-text extraction backed by `poppler-utils`
// (`pdfinfo` and `pdftotext`) through the runtime's bounded files capability.

/** Metadata extracted from a PDF file. */
export interface PdfMetadata {
  /** Resolved path of the PDF file. */
  path: string;
  /** File size in bytes. */
  bytes: number;
  /** Total number of pages. */
  pages: number;
  /** Whether the PDF is encrypted. */
  encrypted: boolean;
  title?: string;
  author?: string;
  subject?: string;
  keywords?: string;
  creator?: string;
  producer?: string;
  creation_date?: string;
  mod_date?: string;
  page_size?: string;
  pdf_version?: string;
}

/** Plain text extracted from a PDF file. */
export interface ExtractedPdfText {
  /** Resolved path of the PDF file. */
  path: string;
  /** File size in bytes. */
  bytes: number;
  /** 1-based first page requested, when set. */
  first_page?: number;
  /** 1-based last page requested, when set. */
  last_page?: number;
  /** Extracted UTF-8 plain text (pages separated by form-feed `\f`). */
  text: string;
}

/**
 * Inspect a PDF file's metadata (page count, title, author, creation/modification dates,
 * page size, PDF version, and encryption status).
 *
 * Call this first on unfamiliar or large PDFs to check `pages` before extracting text.
 *
 * @requires files
 */
export async function info(
  args: {
    /** Path to the PDF file inside the files directory. */
    path: string;
  },
  ctx: Ctx,
): Promise<PdfMetadata> {
  const files = requireFiles(ctx, "pdf.info");
  return files.pdfInfo(args.path);
}

/**
 * Extract UTF-8 plain text from a PDF file.
 *
 * Use `first_page` and `last_page` (1-based, inclusive) to read large documents in chunks.
 * Set `layout: true` to preserve physical column/table spacing (`pdftotext -layout`).
 * Pages are separated by form-feed (`\f`). Output is capped at 10 MiB.
 *
 * @requires files
 */
export async function extract_text(
  args: {
    /** Path to the PDF file inside the files directory. */
    path: string;
    /** 1-based first page to extract (inclusive). */
    first_page?: number;
    /** 1-based last page to extract (inclusive). */
    last_page?: number;
    /** Preserve physical layout using spaces (default `false`). */
    layout?: boolean;
  },
  ctx: Ctx,
): Promise<ExtractedPdfText> {
  const files = requireFiles(ctx, "pdf.extract_text");
  return files.pdfText(args.path, {
    first_page: args.first_page,
    last_page: args.last_page,
    layout: args.layout,
  });
}
