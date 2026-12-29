// A workflow as the canvas draws it, and back. Steps are found by an id that stays the same when
// their name changes; the definition only knows names.

/** The ways out of a step that decides. */
export const EXITS = { if: ["yes", "no"], wait: ["received", "timeout"] };

const COLUMN = 250;
const ROW = 135;

let count = 0;
export const newId = () => `step-${++count}`;

const edge = (source, exit, target) => ({
  id: `${source}.${exit ?? ""}>${target}`,
  source,
  sourceHandle: exit ?? null,
  target,
  type: "smoothstep",
});

/** `{nodes, edges}` of a definition. Steps without a place are laid out. */
export function toGraph({ steps = [], layout = {} }) {
  const ids = steps.map(newId);
  const nodes = steps.map(({ needs: _, ...step }, n) => ({
    id: ids[n],
    type: "step",
    position: layout[step.name] ?? null,
    data: { step },
  }));
  const edges = steps.flatMap((step, n) => {
    const needs = step.needs ?? (n > 0 ? [steps[n - 1].name] : []);
    return needs.flatMap((need) => {
      const [name, exit] = need.split(".");
      const from = steps.findIndex((other) => other.name === name);
      if (from < 0) return [];
      // Without an exit, any of them leads on
      const exits = exit ? [exit] : (EXITS[steps[from].kind] ?? [null]);
      return exits.map((exit) => edge(ids[from], exit, ids[n]));
    });
  });
  const placed = nodes.every((node) => node.position);
  return { nodes: placed ? nodes : arrange(nodes, edges), edges, placed: placed && nodes.length > 0 };
}

/** Steps in an order in which each comes after those it needs, else as they are. */
export function ordered(nodes, edges) {
  const left = [...nodes];
  const done = new Set();
  const order = [];
  while (left.length > 0) {
    const n = left.findIndex((node) => edges.every((e) => e.target !== node.id || done.has(e.source)));
    const [node] = left.splice(Math.max(n, 0), 1);
    done.add(node.id);
    order.push(node);
  }
  return order;
}

/** The steps of a definition, with `needs` where the step above is not the only one. */
export function toSteps(nodes, edges) {
  const order = ordered(nodes, edges);
  return order.map((node, n) => {
    const { name, kind, ...fields } = node.data.step;
    const needs = [];
    for (const from of order) {
      const exits = edges.filter((e) => e.source === from.id && e.target === node.id).map((e) => e.sourceHandle);
      if (exits.length === 0) continue;
      const all = EXITS[from.data.step.kind];
      const parent = from.data.step.name;
      if (!all || all.every((exit) => exits.includes(exit))) needs.push(parent);
      else needs.push(...exits.map((exit) => `${parent}.${exit}`));
    }
    const above = n > 0 ? [order[n - 1].data.step.name] : [];
    const usual = needs.length === above.length && needs.every((need, i) => need === above[i]);
    return { name, kind, ...(usual ? {} : { needs }), ...fields };
  });
}

export const toLayout = (nodes) =>
  Object.fromEntries(
    nodes.map((node) => [node.data.step.name, { x: Math.round(node.position.x), y: Math.round(node.position.y) }]),
  );

/** Every step below those it needs, and those side by side that can run so. */
export function arrange(nodes, edges) {
  const rows = [];
  const row = new Map();
  const order = ordered(nodes, edges);
  const put = (id, at) => {
    row.set(id, at);
    rows[at] ??= [];
    rows[at].push(id);
  };
  for (const { id } of order) {
    const parents = edges.filter((e) => e.target === id && row.has(e.source));
    put(id, Math.max(-1, ...parents.map((e) => row.get(e.source))) + 1);
  }
  // A line that passes a row takes a place in it, or it would run behind the steps there
  const links = edges.flatMap((e) => {
    let from = { source: e.source, sourceHandle: e.sourceHandle };
    const passed = [];
    for (let at = row.get(e.source) + 1; at < row.get(e.target); at += 1) {
      const id = `${e.id}@${at}`;
      put(id, at);
      passed.push({ ...from, target: id });
      from = { source: id };
    }
    return [...passed, { ...from, target: e.target }];
  });
  const center = new Map();
  for (const ids of rows) {
    // Below the middle of the parents, branches in the order of the exits
    const wish = (id) => {
      const parents = links.filter((e) => e.target === id && center.has(e.source));
      if (parents.length === 0) return 0;
      // One that leads here by both of its exits counts once
      const sides = new Map();
      for (const { source, sourceHandle } of parents) {
        const side = { yes: -0.25, received: -0.25, no: 0.25, timeout: 0.25 }[sourceHandle] ?? 0;
        sides.set(source, (sides.get(source) ?? 0) + side);
      }
      const at = [...sides].map(([source, side]) => center.get(source) + (ids.length > 1 ? side : 0));
      return at.reduce((a, b) => a + b, 0) / at.length;
    };
    const wishes = ids.map((id) => [id, wish(id)]).sort((a, b) => a[1] - b[1]);
    const middle = wishes.reduce((total, [, at]) => total + at, 0) / ids.length;
    wishes.forEach(([id], n) => {
      center.set(id, middle + n - (ids.length - 1) / 2);
    });
  }
  return nodes.map((node) => ({
    ...node,
    position: { x: center.get(node.id) * COLUMN, y: row.get(node.id) * ROW },
  }));
}

/** The ids of the steps that end before `id` starts. */
export function ancestors(id, edges) {
  const found = new Set();
  const look = [id];
  while (look.length > 0) {
    const target = look.pop();
    for (const { source } of edges.filter((e) => e.target === target)) {
      if (!found.has(source)) {
        found.add(source);
        look.push(source);
      }
    }
  }
  return found;
}

/** Adds the connection, unless it is there or would lead in a circle. */
export function connect(edges, source, exit, target) {
  if (source === target || ancestors(source, edges).has(target)) return edges;
  const added = edge(source, exit, target);
  return edges.some((e) => e.id === added.id) ? edges : [...edges, added];
}

/** `nodes` after the step `id` got another name, which the expressions of the others follow. */
export function rename(nodes, id, name) {
  const old = nodes.find((node) => node.id === id).data.step.name;
  const reference = new RegExp(`(\\bsteps\\.)${old}(?![A-Za-z0-9_])|(\\bsteps\\[")${old}(?="\\])`, "g");
  const follow = (value) => {
    if (typeof value === "string") return value.replace(reference, (_, dot, key) => (dot ?? key) + name);
    if (Array.isArray(value)) return value.map(follow);
    if (value && typeof value === "object") {
      return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, follow(item)]));
    }
    return value;
  };
  return nodes.map((node) => {
    const step = node.id === id ? { ...node.data.step, name } : follow(node.data.step);
    return { ...node, data: { ...node.data, step } };
  });
}
