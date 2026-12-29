import assert from "node:assert/strict";
import { test } from "node:test";
import { ancestors, connect, rename, toGraph, toLayout, toSteps } from "../src/graph.js";

const step = (name, needs, kind = "map") => ({ name, kind, ...(needs ? { needs } : {}), expression: "1" });
const through = (steps) => {
  const { nodes, edges } = toGraph({ steps });
  return toSteps(nodes, edges);
};

test("a definition stays the same", () => {
  const steps = [
    step("check", undefined, "if"),
    step("large", ["check.yes"]),
    step("after"),
    step("small", ["check.no"]),
    step("alone", []),
    step("join", ["after", "small"]),
  ];
  assert.deepEqual(through(steps), steps);
});

test("both exits are the step itself", () => {
  const steps = [step("check", undefined, "if"), step("any", ["check"])];
  assert.deepEqual(through(steps), [steps[0], step("any")]);
  assert.equal(toGraph({ steps }).edges.length, 2);
});

test("steps come after those they need", () => {
  assert.deepEqual(through([step("b", ["a"]), step("a", [])]), [step("a"), step("b")]);
});

test("connections do not lead in circles", () => {
  const { nodes, edges } = toGraph({ steps: [step("a"), step("b"), step("c")] });
  const [a, , c] = nodes.map((node) => node.id);
  assert.equal(connect(edges, c, null, a), edges);
  assert.equal(connect(edges, a, null, a), edges);
  const more = connect(edges, a, null, c);
  assert.equal(more.length, 3);
  assert.equal(connect(more, a, null, c), more);
  assert.equal(ancestors(c, more).size, 2);
});

test("expressions follow a new name", () => {
  const steps = [
    step("doc"),
    { name: "a", kind: "map", expression: '.steps.doc.id + .steps.doc_2.id + .steps["doc"].id + "doc"' },
    { name: "b", kind: "email", subject: "{{ steps.doc.id }}", format: { lists: [".steps.doc"] } },
  ];
  const { nodes } = toGraph({ steps });
  const [, a, b] = rename(nodes, nodes[0].id, "file").map((node) => node.data.step);
  assert.equal(a.expression, '.steps.file.id + .steps.doc_2.id + .steps["file"].id + "doc"');
  assert.equal(b.subject, "{{ steps.file.id }}");
  assert.deepEqual(b.format.lists, [".steps.file"]);
});

test("steps do not overlap, and lines do not run behind them", () => {
  const { nodes, edges, placed } = toGraph({
    steps: [step("check", undefined, "if"), step("yes", ["check.yes"]), step("end", ["yes", "check.no"])],
  });
  assert.equal(placed, false);
  const at = toLayout(nodes);
  assert.ok(at.check.y < at.yes.y && at.yes.y < at.end.y);
  // The line from `no` goes down at the right of the middle of `check`
  assert.ok(at.yes.x + 105 < at.check.x + 30, JSON.stringify(at));
  assert.equal(edges.length, 3);
});

test("places are kept", () => {
  const layout = { a: { x: 5, y: 7 } };
  const graph = toGraph({ steps: [step("a")], layout });
  assert.equal(graph.placed, true);
  assert.deepEqual(toLayout(graph.nodes), layout);
});
