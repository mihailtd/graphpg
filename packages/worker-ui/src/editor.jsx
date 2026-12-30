// The editor of a workflow: a canvas with the steps, and the form of the selected one.
import { ReactFlowProvider, useReactFlow } from "@xyflow/react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api, useLoaded } from "./api.js";
import { Canvas } from "./canvas.jsx";
import { examplePayload, findTable } from "./changes.js";
import { Json, Page } from "./components.jsx";
import { StepForm, WorkflowForm } from "./forms.jsx";
import { ancestors, arrange, connect, newId, rename, toGraph, toLayout, toSteps } from "./graph.js";
import { KINDS } from "./kinds.js";
import { href } from "./router.js";
import { RunButton } from "./run.jsx";

const NAME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,99}$/;
// Below the buttons
const FIT = { maxZoom: 1, padding: { top: "64px", x: "24px", bottom: "24px" } };
const EMPTY = { queue: "", steps: [] };

// What is not saved outlives a reload, or a look at another page
const drafts = {
  key: (name) => `graphpg-workflow:${name}`,
  read(name) {
    try {
      return JSON.parse(sessionStorage.getItem(this.key(name)));
    } catch {
      return null;
    }
  },
  write(name, draft) {
    try {
      if (draft) sessionStorage.setItem(this.key(name), JSON.stringify(draft));
      else sessionStorage.removeItem(this.key(name));
    } catch {
      // Without storage there are no drafts
    }
  },
};

/** `id` is empty for a new workflow; `?from=` copies another one. */
export default function WorkflowEditor({ id, query }) {
  const from = id || query.get("from");
  const workflow = useLoaded(from ? `workflows/${encodeURIComponent(from)}` : null);
  const options = useLoaded("editor");
  const runs = useLoaded(id ? `workflows/${encodeURIComponent(id)}/runs` : null);
  const lastRun = runs.data?.runs[0]?.id;
  const run = useLoaded(lastRun ? `jobs/${encodeURIComponent(lastRun)}` : null);
  const error = workflow.error ?? options.error;
  const editable = options.data?.editable && (!id || (workflow.data?.editable ?? true));
  if (error || !options.data || (from && !workflow.data) || !editable) {
    const locked = options.data && (!from || workflow.data) && !editable;
    return (
      <Page
        title={id || "New workflow"}
        error={error?.message ?? (locked ? "This workflow is defined in the configuration, and changed there." : null)}
        loading={!locked}
      />
    );
  }
  return (
    <ReactFlowProvider>
      <Editor name={id} saved={workflow.data} copyOf={id ? null : from} options={options.data} run={run.data} />
    </ReactFlowProvider>
  );
}

function Editor({ name, saved, copyOf, options, run }) {
  const [version, setVersion] = useState(name ? saved.version : null);
  const [draft] = useState(() => (copyOf ? null : drafts.read(name)));
  const initial = useMemo(() => {
    const definition = draft?.definition ?? saved?.definition ?? { ...EMPTY, queue: options.queues[0] ?? "" };
    const { steps, layout, ...meta } = definition;
    return { meta, ...toGraph({ steps, layout }) };
  }, [draft, saved, options]);
  const [restored, setRestored] = useState(draft !== null);
  const [newName, setNewName] = useState(() => draft?.newName ?? (copyOf ? `${copyOf}-copy` : ""));
  const [meta, setMeta] = useState(initial.meta);
  const [nodes, setNodes] = useState(initial.nodes);
  const [edges, setEdges] = useState(initial.edges);
  // Whether someone put the steps where they are
  const [placed, setPlaced] = useState(initial.placed);
  const [selected, setSelected] = useState(null);
  const [problems, setProblems] = useState([]);
  const [status, setStatus] = useState({});
  const [removed, setRemoved] = useState(null);
  const [wide, setWide] = useState(false);
  const { fitView } = useReactFlow();
  const panel = useRef(null);

  const definition = useMemo(
    () => ({ ...meta, steps: toSteps(nodes, edges), ...(placed ? { layout: toLayout(nodes) } : {}) }),
    [meta, nodes, edges, placed],
  );
  const text = JSON.stringify(definition);
  const [savedText, setSavedText] = useState(() => (draft || !name ? null : text));
  const changed = text !== savedText && (nodes.length > 0 || Boolean(name));

  useEffect(() => {
    drafts.write(name, changed ? { definition: JSON.parse(text), newName, version } : null);
  }, [name, changed, text, newName, version]);

  useEffect(() => {
    if (!changed) return undefined;
    const ask = (event) => event.preventDefault();
    window.addEventListener("beforeunload", ask);
    return () => window.removeEventListener("beforeunload", ask);
  }, [changed]);

  // Problems are found while the workflow is made, without the places of the steps
  const content = JSON.stringify({ ...definition, layout: undefined });
  useEffect(() => {
    if (JSON.parse(content).steps.length === 0) {
      setProblems([]);
      return undefined;
    }
    const abort = new AbortController();
    const timer = setTimeout(() => {
      api("editor/check", "POST", { name, definition: JSON.parse(content) }, { signal: abort.signal }).then(
        (answer) => setProblems(answer.problems),
        () => {},
      );
    }, 500);
    return () => {
      clearTimeout(timer);
      abort.abort();
    };
  }, [name, content]);

  const update = (nextNodes, nextEdges, fit = false) => {
    setNodes(placed ? nextNodes : arrange(nextNodes, nextEdges));
    setEdges(nextEdges);
    if (fit) setTimeout(() => fitView({ ...FIT, duration: 200 }), 50);
  };

  const select = (id) => {
    setSelected(id);
    setNodes((nodes) => nodes.map((node) => ({ ...node, selected: node.id === id })));
  };

  const add = (kind) => {
    const names = new Set(nodes.map((node) => node.data.step.name));
    let name = kind;
    for (let n = 2; names.has(name); n += 1) name = `${kind}_${n}`;
    const id = newId();
    const last = selected ?? (nodes.length > 0 ? toLast(nodes, edges) : null);
    const parent = nodes.find((node) => node.id === last);
    const exit = parent && { if: "yes", wait: "received" }[parent.data.step.kind];
    // The first way out that leads nowhere yet
    const taken = edges.some((edge) => edge.source === last && edge.sourceHandle === exit);
    const other = { yes: "no", received: "timeout" }[exit];
    const step = { name, kind, ...KINDS[kind].start };
    const position = parent ? { x: parent.position.x, y: parent.position.y + 130 } : { x: 0, y: 0 };
    while (nodes.some((node) => node.position.x === position.x && node.position.y === position.y)) position.x += 250;
    const node = { id, type: "step", position, data: { step }, selected: true };
    update(
      [...nodes.map((node) => ({ ...node, selected: false })), node],
      last ? connect(edges, last, (taken ? other : exit) ?? null, id) : edges,
      true,
    );
    setSelected(id);
    setRemoved(null);
    panel.current?.scrollTo(0, 0);
  };

  const remove = (ids) => {
    const gone = new Set(ids);
    const label = nodes
      .filter((node) => gone.has(node.id))
      .map((node) => node.data.step.name)
      .join(", ");
    setRemoved({ nodes, edges, label });
    let left = edges;
    for (const id of ids) {
      // What came after it now comes after what was before it
      const into = left.filter((edge) => edge.target === id);
      const out = left.filter((edge) => edge.source === id);
      left = left.filter((edge) => edge.target !== id && edge.source !== id);
      for (const a of into) for (const b of out) left = connect(left, a.source, a.sourceHandle, b.target);
    }
    update(
      nodes.filter((node) => !gone.has(node.id)),
      left,
    );
    if (gone.has(selected)) setSelected(null);
  };

  const onNodesChange = useCallback((changes) => {
    // Those that are removed go through `onBeforeDelete`
    setNodes((nodes) => changes.applyTo(nodes));
    for (const change of changes) {
      if (change.type === "select" && change.selected) setSelected(change.id);
      if (change.type === "position" && change.dragging) setPlaced(true);
    }
  }, []);
  const onEdgesChange = useCallback((changes) => setEdges((edges) => changes.applyTo(edges)), []);
  const onConnect = (source, exit, target) => update(nodes, connect(edges, source, exit, target));

  const save = async (base = version) => {
    const target = name || newName;
    setStatus({ busy: true });
    try {
      const { version } = await api(`workflows/${encodeURIComponent(target)}`, "PUT", { definition, version: base });
      setVersion(version);
      setSavedText(text);
      setRestored(false);
      setProblems([]);
      drafts.write(name, null);
      setStatus({ done: `Saved as version ${version}. New runs use it.` });
      if (!name) window.location.hash = href(`edit/${encodeURIComponent(target)}`);
    } catch (error) {
      if (error.body?.problems) setProblems(error.body.problems);
      setStatus({
        error: error.body?.problems ? "Not saved: solve the problems first." : error.message,
        conflict: error.status === 409 ? error.body?.version : undefined,
      });
    }
  };

  const node = nodes.find((node) => node.id === selected);
  const before = useMemo(() => (node ? ancestors(node.id, edges) : new Set()), [node, edges]);
  const table = meta.on_change && findTable(options.tables ?? [], meta.on_change.table);
  // What its expressions can use, with the values of the last run
  const data = useMemo(() => {
    const outputs = Object.fromEntries((run?.steps ?? []).map((step) => [step.name, step.output]));
    const steps = nodes.filter((node) => before.has(node.id)).map((node) => node.data.step.name);
    const inputs = Object.fromEntries((meta.inputs ?? []).map((i) => [i.name, i.default ?? null]));
    // The columns that the table has, whatever the last run was about
    const change = table && examplePayload(meta.on_change, table, options.context);
    const last = change && run?.payload?.table?.name === table.name ? run.payload : {};
    const row = (name) => change[name] && { ...change[name], ...last[name] };
    return {
      payload: change ? { ...change, ...last, old: row("old"), new: row("new") } : { ...inputs, ...run?.payload },
      steps: Object.fromEntries(steps.map((name) => [name, outputs[name] ?? null])),
      job: { id: "", workflow: name, attempt: 1 },
    };
  }, [nodes, before, meta.inputs, meta.on_change, table, options.context, run, name]);
  const after = useMemo(
    () => new Set(node ? nodes.filter((other) => ancestors(other.id, edges).has(node.id)).map((n) => n.id) : []),
    [node, nodes, edges],
  );
  const result = node && run?.steps?.find((step) => step.name === node.data.step.name);

  const addInputs = (variables) => {
    const inputs = meta.inputs ?? [];
    const missing = variables.filter((variable) => !inputs.some((input) => input.name === variable.name));
    if (missing.length > 0) setMeta({ ...meta, inputs: [...inputs, ...missing] });
    const values = variables.map(({ name }) => `${name}: .payload.${name}`).join(", ");
    setStep({ ...node.data.step, variables: `{${values}}` });
  };
  const setStep = (step) =>
    setNodes((nodes) => nodes.map((n) => (n.id === selected ? { ...n, data: { ...n.data, step } } : n)));

  const shown = nodes.map((node) => {
    const problem = problems.some(({ step }) => step === node.data.step.name);
    return problem === Boolean(node.data.problem) ? node : { ...node, data: { ...node.data, problem } };
  });
  const canSave = !status.busy && nodes.length > 0 && (name || NAME.test(newName)) && changed;

  return (
    <main className={`editor ${wide ? "wide" : ""}`}>
      <header className="page-header">
        <div>
          {name ? (
            <h1>{name}</h1>
          ) : (
            <input
              className="title"
              aria-label="Name of the workflow"
              placeholder="Name of the workflow"
              value={newName}
              onChange={(event) => setNewName(event.target.value)}
              aria-invalid={newName !== "" && !NAME.test(newName)}
            />
          )}
          <p className={status.error || (newName && !NAME.test(newName)) ? "bad" : "muted"} role="status">
            {status.error ??
              (newName && !name && !NAME.test(newName)
                ? "The name can have letters, digits, -, _ and ."
                : status.done && !changed
                  ? status.done
                  : restored && changed
                    ? "These are your changes from before, not saved yet."
                    : changed
                      ? "Not saved yet"
                      : version && `Version ${version}`)}{" "}
            {status.conflict && (
              <button type="button" onClick={() => save(status.conflict)}>
                Replace version {status.conflict} with mine
              </button>
            )}
          </p>
        </div>
        <div className="actions">
          {name && changed && (
            <button
              type="button"
              onClick={() => {
                drafts.write(name, null);
                window.location.reload();
              }}
            >
              Discard changes
            </button>
          )}
          {name && !changed && (
            <RunButton
              name={name}
              inputs={meta.inputs}
              example={table && examplePayload(meta.on_change, table, options.context)}
            />
          )}
          <a className="button" href={href(name ? `workflows/${encodeURIComponent(name)}` : "workflows")}>
            Close
          </a>
          <button type="button" className="primary" disabled={!canSave} onClick={() => save()}>
            Save
          </button>
        </div>
      </header>

      <div className="canvas">
        <Canvas
          nodes={shown}
          edges={edges}
          onNodesChange={onNodesChange}
          onEdgesChange={onEdgesChange}
          onConnect={({ source, sourceHandle, target }) => onConnect(source, sourceHandle, target)}
          isValidConnection={({ source, target }) => source !== target && !ancestors(source, edges).has(target)}
          onPaneClick={() => setSelected(null)}
          onBeforeDelete={async ({ nodes: gone, edges: cut }) => {
            if (gone.length > 0) remove(gone.map((node) => node.id));
            else if (cut.length > 0) {
              const ids = new Set(cut.map((edge) => edge.id));
              update(
                nodes,
                edges.filter((edge) => !ids.has(edge.id)),
              );
            }
            return false;
          }}
          fitViewOptions={FIT}
          deleteKeyCode={["Backspace", "Delete"]}
        >
          <div className="toolbar">
            <select aria-label="Add a step" value="" onChange={(event) => add(event.target.value)}>
              <option value="">Add a step…</option>
              {["Connect", "Data", "Flow"].map((group) => (
                <optgroup key={group} label={group}>
                  {Object.entries(KINDS)
                    .filter(([, kind]) => kind.group === group)
                    .map(([key, { label }]) => (
                      <option key={key} value={key}>
                        {label}
                      </option>
                    ))}
                </optgroup>
              ))}
            </select>
            {nodes.length > 1 && (
              <button
                type="button"
                onClick={() => {
                  setPlaced(false);
                  setNodes(arrange(nodes, edges));
                  setTimeout(() => fitView(FIT), 50);
                }}
              >
                Tidy up
              </button>
            )}
            {node && (
              <button type="button" onClick={() => select(null)}>
                Workflow settings
              </button>
            )}
            {removed && (
              <button
                type="button"
                onClick={() => {
                  setSelected(null);
                  update(
                    removed.nodes.map((node) => ({ ...node, selected: false })),
                    removed.edges,
                  );
                  setRemoved(null);
                }}
              >
                Undo: delete {removed.label}
              </button>
            )}
          </div>
        </Canvas>
        {nodes.length === 0 && <p className="canvas-empty">Add a step to begin.</p>}
      </div>

      <section className="panel" ref={panel} aria-label={node ? `Step ${node.data.step.name}` : "Workflow settings"}>
        <button type="button" className="widen" aria-pressed={wide} onClick={() => setWide(!wide)}>
          {wide ? "Narrower" : "Wider"}
        </button>
        {node ? (
          <StepForm
            key={node.id}
            node={node}
            nodes={nodes}
            runAs={meta.run_as}
            edges={edges}
            blocked={after}
            options={options}
            data={data}
            problems={problems.filter(({ step }) => step === node.data.step.name)}
            onChange={setStep}
            onRename={(name) => setNodes(rename(nodes, node.id, name))}
            onRemove={() => remove([node.id])}
            onInputs={addInputs}
            onConnect={onConnect}
            onDisconnect={(id) =>
              update(
                nodes,
                edges.filter((edge) => edge.id !== id),
              )
            }
          />
        ) : (
          <WorkflowForm meta={meta} options={options} problems={problems} onChange={setMeta} />
        )}
        {!node && problems.length > 0 && (
          <>
            <h3>Problems</h3>
            <ul className="problems">
              {problems.map(({ step, field, message }) => (
                <li key={`${step}.${field}.${message}`}>
                  {step ? (
                    <button
                      type="button"
                      className="link"
                      onClick={() => select(nodes.find((node) => node.data.step.name === step)?.id ?? null)}
                    >
                      {step}
                    </button>
                  ) : (
                    "Workflow"
                  )}
                  {field && `, ${field}`}: {message}
                </li>
              ))}
            </ul>
          </>
        )}
        {result && (
          <details className="last-result">
            <summary>Result of the last run</summary>
            {result.error && <p className="bad">{result.error}</p>}
            <Json value={result.output ?? null} />
          </details>
        )}
      </section>
    </main>
  );
}

/** The step that a new one follows when none is selected: the last that leads nowhere. */
function toLast(nodes, edges) {
  const ends = nodes.filter((node) => !edges.some((edge) => edge.source === node.id));
  return (ends.at(-1) ?? nodes.at(-1)).id;
}
