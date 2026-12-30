// Draws the diagrams of the docs: node diagrams/build.mjs
//
// They are about as wide as the text of a page, so a size here is nearly the size on the screen. Keep them
// readable: no text under 15, few boxes, and what needs a sentence goes into the page. The site puts
// them into the page (theme/components/Diagram.vue), in its light or dark colors. GitHub shows the files, which
// follow the reader's system.
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const out = join(dirname(fileURLToPath(import.meta.url)), "../src/public/diagrams");
const WIDTH = 688;

const colors = (c) =>
  Object.entries(c)
    .map(([name, value]) => `--d-${name}:${value}`)
    .join(";");
const light = {
  bg: "#ffffff",
  box: "#f4f6f8",
  line: "#c3cbd4",
  ink: "#1f2328",
  text: "#4b5663",
  arrow: "#57606a",
  focus: "#1d64a6",
  tint: "#e3eefa",
  hot: "#9c277e",
};
const dark = {
  bg: "#1b1b1f",
  box: "#26272d",
  line: "#4a4d57",
  ink: "#f0f2f5",
  text: "#b9c0ca",
  arrow: "#a3acb8",
  focus: "#7fb2e5",
  tint: "#1d3348",
  hot: "#f07cc8",
};
const style = `.diagram-art{${colors(light)}}@media (prefers-color-scheme:dark){.diagram-art{${colors(dark)}}}`;

const escapeText = (text) => text.replace(/&/g, "&amp;").replace(/</g, "&lt;");

function text(x, y, content, { size = 16, fill = "text", weight = 400, anchor = "middle" } = {}) {
  return `<text x="${x}" y="${y}" font-size="${size}" font-weight="${weight}" fill="var(--d-${fill})" text-anchor="${anchor}">${escapeText(content)}</text>`;
}

/** A box with a name and lines below it. `focus`: what the diagram is about; at most one or two. */
function box(x, y, w, h, title, lines = [], { focus = false } = {}) {
  const top = y + h / 2 - (lines.length * 21) / 2 + 6;
  return [
    `<rect x="${x}" y="${y}" width="${w}" height="${h}" rx="10" fill="var(--d-${focus ? "tint" : "box"})" stroke="var(--d-${focus ? "focus" : "line"})" stroke-width="${focus ? 2 : 1.5}"/>`,
    text(x + w / 2, top, title, { size: 19, fill: "ink", weight: 650 }),
    ...lines.map((line, i) => text(x + w / 2, top + 22 + i * 20, line)),
  ].join("");
}

/** Around boxes that belong together. */
function zone(x, y, w, h, label, { bottom = false } = {}) {
  return (
    `<rect x="${x}" y="${y}" width="${w}" height="${h}" rx="14" fill="none" stroke="var(--d-line)" stroke-width="1.5" stroke-dasharray="5 5"/>` +
    text(x + 16, bottom ? y + h - 13 : y + 24, label, { size: 15, weight: 600, anchor: "start" })
  );
}

/** Through the points, with round corners. `n` is the number of a step in the page. */
function arrow(points, { n, at, hot = false, dashed = false } = {}) {
  const color = hot ? "hot" : "arrow";
  let path = `M${points[0]}`;
  for (let i = 1; i < points.length - 1; i++) {
    const [before, corner, after] = [points[i - 1], points[i], points[i + 1]];
    const near = (to) => corner.map((value, axis) => value + Math.sign(to[axis] - value) * 10);
    path += `L${near(before)}Q${corner} ${near(after)}`;
  }
  path += `L${points.at(-1)}`;
  let art = `<path d="${path}" fill="none" stroke="var(--d-${color})" stroke-width="2"${dashed ? ' stroke-dasharray="6 5"' : ""} marker-end="url(#${color})"/>`;
  if (n) {
    const [x, y] = at ?? [(points[0][0] + points[1][0]) / 2, (points[0][1] + points[1][1]) / 2];
    art += `<circle cx="${x}" cy="${y}" r="14" fill="var(--d-${color})"/>${text(x, y + 5.5, String(n), { size: 16, fill: "bg", weight: 700 })}`;
  }
  return art;
}

/** Words beside an arrow. */
const note = (x, y, content, options) => text(x, y, content, { size: 16, fill: "ink", ...options });

function save(name, height, label, parts) {
  const head = (id) =>
    `<marker id="${id}" markerWidth="9" markerHeight="9" refX="7" refY="4.5" orient="auto" markerUnits="userSpaceOnUse" viewBox="0 0 9 9"><path d="M0 0 9 4.5 0 9z" fill="var(--d-${id})"/></marker>`;
  // Ids are for the whole page once a diagram is part of it
  const art = `<defs>${head("arrow")}${head("hot")}</defs>${parts.join("")}`
    .replaceAll('id="', `id="${name}-`)
    .replaceAll("url(#", `url(#${name}-`);
  writeFileSync(
    join(out, `${name}.svg`),
    `<svg class="diagram-art" role="img" aria-label="${escapeText(label)}" xmlns="http://www.w3.org/2000/svg" viewBox="-8 -8 ${WIDTH + 16} ${height + 16}" width="${WIDTH + 16}" height="${height + 16}" font-family="Inter, system-ui, -apple-system, 'Segoe UI', sans-serif"><style>${style}</style><rect x="-8" y="-8" width="100%" height="100%" rx="12" fill="var(--d-bg)"/>${art}</svg>\n`,
  );
}

mkdirSync(out, { recursive: true });

// Files with the rights of the user: worker-user-storage.md
save("user-storage", 436, "Files with the rights of the user", [
  zone(2, 236, 684, 198, "Your servers", { bottom: true }),
  arrow(
    [
      [104, 52],
      [104, 20],
      [584, 20],
      [584, 50],
    ],
    { n: 8, at: [344, 20], dashed: true },
  ),
  arrow(
    [
      [192, 94],
      [254, 94],
    ],
    { n: 1 },
  ),
  arrow(
    [
      [104, 136],
      [104, 256],
    ],
    { n: 2, at: [104, 190] },
  ),
  arrow(
    [
      [192, 322],
      [254, 322],
    ],
    { n: 3 },
  ),
  arrow(
    [
      [432, 288],
      [494, 288],
    ],
    { n: 4 },
  ),
  arrow(
    [
      [496, 356],
      [434, 356],
    ],
    { n: 5 },
  ),
  arrow(
    [
      [540, 258],
      [540, 190],
      [344, 190],
      [344, 138],
    ],
    { n: 6, at: [442, 190], hot: true },
  ),
  arrow(
    [
      [628, 258],
      [628, 138],
    ],
    { n: 7, at: [628, 190] },
  ),
  box(16, 52, 176, 84, "Your app", ["Ann works here"]),
  box(256, 52, 176, 84, "OAuth provider", ["knows Ann"]),
  box(496, 52, 176, 84, "S3 storage", ["bucket per company"]),
  box(16, 258, 176, 128, "graphpg", ["checks the token"]),
  box(256, 258, 176, 128, "PostgreSQL", ["Row-Level Security", "decides on each row"], { focus: true }),
  box(496, 258, 176, 128, "graphpg-worker", ["acts for Ann"]),
]);

// Events: events.md
save("event-triggers", 330, "From a change to your endpoint", [
  zone(2, 2, 214, 326, "One transaction"),
  arrow(
    [
      [109, 126],
      [109, 214],
    ],
    { n: 1 },
  ),
  arrow([
    [200, 256],
    [260, 256],
  ]),
  arrow(
    [
      [424, 256],
      [490, 256],
    ],
    { n: 2 },
  ),
  arrow(
    [
      [302, 214],
      [302, 172],
      [382, 172],
      [382, 212],
    ],
    { n: 3, at: [342, 172], dashed: true },
  ),
  arrow(
    [
      [342, 158],
      [342, 114],
    ],
    { dashed: true },
  ),
  note(396, 178, "no answer: try again", { anchor: "start" }),
  note(358, 141, "after the last try", { anchor: "start" }),
  box(18, 42, 182, 84, "Your change", ["to a table"]),
  box(18, 216, 182, 84, "The event", ["a row beside it"]),
  box(262, 216, 162, 84, "graphpg", ["sends events"], { focus: true }),
  box(492, 216, 192, 84, "Your endpoint", ["gets a signed POST"]),
  box(262, 28, 162, 84, "Dead letter", ["kept for replay"]),
]);

// Hybrid search: ai-agents.md and the home page
save("search-vectors", 268, "Hybrid search in one SQL statement", [
  zone(178, 2, 508, 264, "One SQL statement"),
  arrow([
    [142, 134],
    [164, 134],
    [164, 86],
    [194, 86],
  ]),
  arrow([
    [142, 152],
    [164, 152],
    [164, 200],
    [194, 200],
  ]),
  arrow([
    [406, 86],
    [440, 86],
    [440, 128],
    [466, 128],
  ]),
  arrow([
    [406, 200],
    [440, 200],
    [440, 158],
    [466, 158],
  ]),
  box(2, 101, 140, 84, "A search", ["text and vector"]),
  box(196, 44, 210, 84, "Best by words", ["BM25, full text"]),
  box(196, 158, 210, 84, "Best by meaning", ["vector index"]),
  box(468, 94, 202, 98, "One ranking", ["high in both lists", "comes first"], { focus: true }),
]);

// The chain of types: type-safety.md
save("type-chain", 262, "From a migration to the type checker", [
  arrow(
    [
      [194, 48],
      [244, 48],
    ],
    { n: 1 },
  ),
  arrow([
    [440, 48],
    [490, 48],
  ]),
  arrow(
    [
      [588, 92],
      [588, 168],
    ],
    { n: 2 },
  ),
  arrow(
    [
      [492, 214],
      [442, 214],
    ],
    { n: 3 },
  ),
  arrow(
    [
      [246, 214],
      [196, 214],
    ],
    { n: 4 },
  ),
  box(2, 4, 192, 88, "Your migration", ["SQL or Drizzle"]),
  box(246, 4, 194, 88, "PostgreSQL", ["the only source"]),
  box(492, 4, 194, 88, "graphpg", ["reads the catalog"]),
  box(492, 170, 194, 88, "The contract", ["GraphQL, OpenAPI"]),
  box(246, 170, 194, 88, "Types", ["made by generators"]),
  box(2, 170, 192, 88, "Type checker", ["shows what broke"], { focus: true }),
]);

// CI: pipelines.md
const jobs = [
  ["test", "Rust tests with PostgreSQL"],
  ["e2e", "migrate, seed, query"],
  ["example", "serve the blog example"],
  ["image", "build and start (PRs only)"],
];
save("pipeline-ci", 292, "The jobs of CI", [
  ...jobs.map((_, i) =>
    arrow([
      [194, 118 + i * 19],
      [218 + Math.abs(1.5 - i) * -8 + 12, 118 + i * 19],
      [218 + Math.abs(1.5 - i) * -8 + 12, 34 + i * 75],
      [266, 34 + i * 75],
    ]),
  ),
  box(2, 96, 192, 100, "check", ["types, lint, format", "in about a minute"], { focus: true }),
  ...jobs.map(
    ([name, does], i) =>
      `<rect x="268" y="${4 + i * 75}" width="418" height="60" rx="10" fill="var(--d-box)" stroke="var(--d-line)" stroke-width="1.5"/>` +
      text(290, 40 + i * 75, name, { size: 19, fill: "ink", weight: 650, anchor: "start" }) +
      text(390, 40 + i * 75, does, { anchor: "start" }),
  ),
]);

// Publish: pipelines.md
save("pipeline-publish", 300, "The jobs of a release", [
  arrow([
    [186, 48],
    [246, 48],
  ]),
  arrow([
    [430, 34],
    [500, 34],
  ]),
  arrow(
    [
      [340, 92],
      [340, 150],
      [94, 150],
      [94, 206],
    ],
    { dashed: true },
  ),
  arrow([
    [186, 252],
    [246, 252],
  ]),
  arrow([
    [430, 252],
    [466, 252],
    [466, 66],
    [500, 66],
  ]),
  arrow([
    [594, 92],
    [594, 206],
  ]),
  note(110, 140, "not checked yet, or main", { anchor: "start" }),
  box(2, 4, 184, 88, "plan", ["and verify the tag"]),
  box(248, 4, 182, 88, "promote", ["reuse images"]),
  box(502, 4, 184, 88, "merge", ["tag and sign"], { focus: true }),
  box(2, 208, 184, 88, "CI", ["all of the above"]),
  box(248, 208, 182, 88, "build", ["and scan with Trivy"]),
  box(502, 208, 184, 88, "release", ["on GitHub, for tags"]),
]);

// Two subgraphs on one database: federation-and-rbac.md
save("subgraphs", 372, "Two subgraphs on one database", [
  arrow([
    [284, 72],
    [284, 104],
    [154, 104],
    [154, 138],
  ]),
  arrow([
    [404, 72],
    [404, 104],
    [534, 104],
    [534, 138],
  ]),
  arrow([
    [154, 232],
    [154, 268],
    [284, 268],
    [284, 298],
  ]),
  arrow([
    [534, 232],
    [534, 268],
    [404, 268],
    [404, 298],
  ]),
  box(214, 4, 260, 68, "Router", ["Apollo, Hive or Cosmo"]),
  box(34, 140, 240, 92, "Sales", ["graphpg as sales_svc", "port 4001"], { focus: true }),
  box(414, 140, 240, 92, "Billing", ["graphpg as billing_svc", "port 4002"], { focus: true }),
  box(214, 300, 260, 68, "PostgreSQL", ["one database"]),
]);
