/**
 * Exports the data tables the Rust backend needs from the frontend modules
 * into `backend/data/*.json`. The backend embeds them with `include_str!`, so
 * the catalogues keep a single source of truth here in `web/lib`.
 *
 * Run from `web/`: `npx tsx scripts/export-backend-data.ts`
 */

import fs from "node:fs";
import path from "node:path";
import { ALL_TAGS, CATEGORIES, GYMS } from "../lib/gyms";
import { bands, realmGyms, realms, stationProps } from "../lib/realms";
import { BOT_HEADS, TRAINERS } from "../lib/looks";
import { developers } from "../lib/creator-profiles";
import { benchmarkFor } from "../lib/benchmarks";
import { modelCatalog } from "../lib/model-catalog";
import { GRADING_METHODS } from "../lib/search";
import { eventLabels, runStatuses } from "../lib/run-monitor";
import { SPLIT } from "../lib/chain";

const web = path.resolve(__dirname, "..");
const out = path.resolve(web, "..", "backend", "data");

/**
 * Pulls a top-level `const name = { ... };` or `[ ... ];` literal out of a
 * module that does not export it. Only used for plain data literals.
 */
function literal(file: string, name: string): unknown {
  const source = fs.readFileSync(path.join(web, file), "utf8");
  const match = source.match(new RegExp(`const ${name}[^=]*=\\s*([\\[{][\\s\\S]*?\\n[\\]}])`));
  if (!match) throw new Error(`Could not find ${name} in ${file}`);
  return new Function(`return (${match[1]});`)();
}

function write(name: string, value: unknown) {
  fs.mkdirSync(out, { recursive: true });
  fs.writeFileSync(path.join(out, name), JSON.stringify(value, null, 2) + "\n");
  console.log(`wrote backend/data/${name}`);
}

// The static Gym catalogue (`lib/gyms.ts`) with derived tags, grader and checks.
write("gyms.json", { categories: CATEGORIES, gyms: GYMS, allTags: ALL_TAGS, gradingMethods: GRADING_METHODS });

// The realm atlas (`lib/realms.ts`, `realm-catalog.json`, `software-catalog.json`).
write("realms.json", {
  realms,
  realmGyms,
  stationProps,
  bands,
  // Published benchmark credits for built-in realm Gyms (`lib/benchmarks.ts`).
  benchmarks: Object.fromEntries(realmGyms.flatMap((g) => (benchmarkFor(g.id) ? [[g.id, benchmarkFor(g.id)]] : []))),
  developers,
});

// Bot heads, trainer portraits and the legacy palette (`lib/looks.ts`), and base models.
write("looks.json", {
  botHeads: BOT_HEADS,
  trainers: TRAINERS,
  legacyPalette: literal("lib/looks.ts", "legacyPalette"),
  modelCatalog,
});

// Search vocabulary (`lib/search.ts`).
write("search.json", {
  concepts: literal("lib/search.ts", "CONCEPTS"),
  stop: (
    fs.readFileSync(path.join(web, "lib/search.ts"), "utf8").match(/const STOP = new Set\(\s*"([^"]+)"/)?.[1] ?? ""
  ).split(" "),
});

// Run monitor vocabulary (`lib/run-monitor.ts`) and the settlement split (`lib/chain.ts`).
write("monitor.json", { eventKinds: Object.keys(eventLabels), runStatuses, split: SPLIT });
