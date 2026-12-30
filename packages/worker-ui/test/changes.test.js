import assert from "node:assert/strict";
import { test } from "node:test";
import { examplePayload, findTable } from "../src/changes.js";

const column = (name, type, values) => ({ name, type, values });
const orders = {
  schema: "shop",
  name: "orders",
  columns: [column("id", "bigint"), column("state", "state", ["new"]), column("tags", "text[]"), column("at", "date")],
};

test("finds tables with and without their schema", () => {
  const other = { ...orders, schema: "old" };
  assert.equal(findTable([orders], "orders"), orders);
  assert.equal(findTable([other, orders], "shop.orders"), orders);
  assert.equal(findTable([other, orders], "orders"), undefined);
});

test("an example has the rows that the operations have", () => {
  const row = { id: 0, state: "new", tags: [], at: "(date)" };
  const insert = examplePayload({ operations: ["insert"] }, orders);
  assert.deepEqual([insert.op, insert.old, insert.new], ["insert", null, row]);
  const removed = examplePayload({ operations: ["delete"] }, orders);
  assert.deepEqual([removed.op, removed.old, removed.new], ["delete", row, null]);
  assert.deepEqual(examplePayload({}, orders).old, row);
  assert.deepEqual(examplePayload({}, orders, ["user"]).context, { user: "(user)" });
});
