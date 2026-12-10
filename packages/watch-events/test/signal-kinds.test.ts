import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, test } from "bun:test";
import {
  ALL_WATCH_SIGNAL_KINDS,
  GITHUB_WATCH_SIGNAL_KINDS,
  WATCH_SYSTEM_SIGNAL_KINDS,
} from "../src/index";

describe("@centaur/watch-events manifest parity", () => {
  test("exported signal kind tuples match signal-kinds.json 1:1", () => {
    const manifestPath = resolve(import.meta.dir, "../signal-kinds.json");
    const manifest = JSON.parse(readFileSync(manifestPath, "utf8")) as {
      github: string[];
      watch: string[];
    };

    expect([...GITHUB_WATCH_SIGNAL_KINDS]).toEqual(manifest.github);
    expect([...WATCH_SYSTEM_SIGNAL_KINDS]).toEqual(manifest.watch);
    expect([...ALL_WATCH_SIGNAL_KINDS]).toEqual([
      ...manifest.github,
      ...manifest.watch,
    ]);
  });
});
