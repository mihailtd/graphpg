// The steps of a workflow as a graph. Loaded when it is needed: see `lazy` in workflows.jsx.
import { Background, Controls, Handle, Position, ReactFlow } from "@xyflow/react";
import { memo, useMemo } from "react";
import { EXITS, toGraph } from "./graph.js";
import { KINDS, kindLabel, summary } from "./kinds.js";

const Step = memo(({ data: { step, tone, state, problem } }) => {
  const exits = EXITS[step.kind];
  return (
    <div className={`node ${KINDS[step.kind]?.group.toLowerCase() ?? ""} ${tone ?? ""}`}>
      <Handle type="target" position={Position.Top} />
      <div className="node-kind">
        <span>{kindLabel(step.kind)}</span>
        {problem ? <strong className="bad">Problem</strong> : state && <strong className={tone}>{state}</strong>}
      </div>
      <strong className="node-name">{step.name}</strong>
      <div className="node-detail">{summary(step)}</div>
      {exits ? (
        <div className="node-exits">
          {exits.map((exit) => (
            <span key={exit}>
              {exit}
              <Handle type="source" position={Position.Bottom} id={exit} />
            </span>
          ))}
        </div>
      ) : (
        <Handle type="source" position={Position.Bottom} />
      )}
    </div>
  );
});

const nodeTypes = { step: Step };

const FIT = { maxZoom: 1, padding: "24px" };

export function Canvas({ nodes, edges, children, ...props }) {
  return (
    <ReactFlow
      nodes={nodes}
      edges={edges}
      nodeTypes={nodeTypes}
      fitView
      fitViewOptions={FIT}
      minZoom={0.2}
      maxZoom={1.5}
      {...props}
    >
      <Background />
      <Controls showInteractive={false} />
      {children}
    </ReactFlow>
  );
}

/** A definition to look at. `states`: `{step: [label, tone]}` of a run. */
export default function WorkflowGraph({ definition, states }) {
  const graph = useMemo(() => toGraph(definition), [definition]);
  const nodes = graph.nodes.map((node) => {
    const [state, tone] = states?.[node.data.step.name] ?? [];
    return { ...node, data: { ...node.data, state, tone } };
  });
  const rows = new Set(graph.nodes.map((node) => node.position.y)).size;
  return (
    <div className={`canvas ${rows > 3 ? "tall" : ""}`}>
      <Canvas
        nodes={nodes}
        edges={graph.edges}
        nodesDraggable={false}
        nodesConnectable={false}
        nodesFocusable={false}
        edgesFocusable={false}
        elementsSelectable={false}
        zoomOnScroll={false}
        preventScrolling={false}
      />
    </div>
  );
}
