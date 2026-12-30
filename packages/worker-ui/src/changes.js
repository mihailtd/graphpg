// Workflows that run when rows of a table change: what the worker says about the tables.

export const OPERATIONS = [
  ["insert", "A row is added"],
  ["update", "A row is changed"],
  ["delete", "A row is deleted"],
];

export const tableName = (table) => `${table.schema}.${table.name}`;

/** The table that `on_change` names: with its schema, or without when only one is called so. */
export function findTable(tables, name) {
  const found = tables.filter((table) => tableName(table) === name || table.name === name);
  return found.find((table) => tableName(table) === name) ?? (found.length === 1 ? found[0] : undefined);
}

/** A value such as `to_jsonb` makes of the column. */
function example({ type, values }) {
  if (values) return values[0] ?? null;
  if (type.endsWith("[]")) return [];
  if (/^(?:smallint|integer|bigint|numeric|real|double)/.test(type)) return 0;
  if (type === "boolean") return false;
  if (type === "json" || type === "jsonb") return {};
  return `(${type})`;
}

/** The payload of a run that a change starts, with an example for each column. `context`: its names. */
export function examplePayload(change, table, context = []) {
  const operations = change.operations ?? OPERATIONS.map(([name]) => name);
  const op = ["update", "insert", "delete"].find((name) => operations.includes(name)) ?? "update";
  const row = () => Object.fromEntries(table.columns.map((column) => [column.name, example(column)]));
  const has = (...names) => names.some((name) => operations.includes(name));
  return {
    id: "00000000-0000-0000-0000-000000000000",
    createdAt: "2026-01-01T00:00:00Z",
    table: { schema: table.schema, name: table.name },
    op,
    old: has("update", "delete") ? row() : null,
    new: has("update", "insert") ? row() : null,
    context: Object.fromEntries(context.map((name) => [name, `(${name})`])),
  };
}
