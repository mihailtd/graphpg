import { useEffect, useId, useRef, useState } from "react";
import { post, useApi } from "./api.js";
import { Badge, formatNumber, JobBadge, Json, Page, PauseButton, Table, Time } from "./components.jsx";
import { href } from "./router.js";

const KINDS = {
  parse: "Parse text",
  map: "Map data",
  graphql: "GraphQL",
  http: "HTTP request",
  sql: "SQL",
  enqueue: "Add jobs",
};

const FIELDS = {
  from: "Text (jq)",
  expression: "Expression (jq)",
  query: "Query",
  variables: "Variables (jq)",
  params: "Parameters (jq)",
  body: "Body (jq)",
  statement: "Statement",
  payloads: "Payloads (jq)",
};

const workflowPath = (name) => `workflows/${encodeURIComponent(name)}`;
const jobPath = (id) => `jobs/${encodeURIComponent(id)}`;

export function Workflows() {
  const { data, error } = useApi("workflows");
  return (
    <Page
      title="Workflows"
      hint="Steps that pass their results on. Defined under worker.targets in the configuration file."
      error={error}
      loading={!data}
    >
      <Table
        label="Workflows"
        rows={data ?? []}
        rowKey={(w) => w.name}
        empty="No workflows are configured. Add a target with kind: workflow."
        columns={[
          [
            "Workflow",
            (w) => (
              <>
                <a href={href(workflowPath(w.name))}>{w.name}</a> {w.paused && <Badge tone="warn">Paused</Badge>}
                {w.description && <div className="muted">{w.description}</div>}
              </>
            ),
            "wrap",
          ],
          ["Steps", (w) => formatNumber(w.steps.length), "num"],
          ["Runs", (w) => formatNumber(w.runs), "num"],
          ["Failed", (w) => <span className={w.failed ? "bad" : "muted"}>{formatNumber(w.failed)}</span>, "num"],
          ["Last run", (w) => <Time value={w.last_run} />],
          ["Queue", (w) => <a href={href("jobs", { queue: w.queue })}>{w.queue}</a>],
        ]}
      />
    </Page>
  );
}

export function WorkflowDetail({ id: name, query }) {
  const before = query.get("before") ?? "";
  const { data: workflows, error } = useApi("workflows");
  const { data: overview, reload } = useApi("overview");
  const { data: page, error: runsError } = useApi(
    `workflows/${encodeURIComponent(name)}/runs?${new URLSearchParams({ before })}`,
  );
  const workflow = workflows?.find((w) => w.name === name);
  const target = overview?.targets.find((t) => t.name === name);
  const missing = workflows && !workflow ? "This workflow is not in the configuration of this process." : null;
  return (
    <Page
      title={name}
      hint={workflow?.description ?? <a href={href("workflows")}>All workflows</a>}
      error={error ?? missing ?? runsError}
      loading={!workflow}
      actions={
        workflow && (
          <>
            {target && <PauseButton kind="targets" name={name} pause={target.paused} onDone={reload} />}
            <RunButton name={name} />
          </>
        )
      }
    >
      {workflow && (
        <ol className="steps">
          {workflow.steps.map((step) => (
            <li key={step.name}>
              <details>
                <summary>
                  <strong>{step.name}</strong> <Badge>{KINDS[step.kind] ?? step.kind}</Badge>{" "}
                  <span className="muted">{step.detail}</span>
                </summary>
                {step.when && <Code name="Only when (jq)" value={step.when} />}
                {Object.entries(step.code).map(([field, value]) => (
                  <Code key={field} name={FIELDS[field] ?? field} value={value} />
                ))}
              </details>
            </li>
          ))}
        </ol>
      )}
      <h2>Runs</h2>
      <Table
        label="Runs"
        rows={page?.runs ?? []}
        rowKey={(run) => run.id}
        empty="No run has started yet."
        columns={[
          [
            "Run",
            (run) => (
              <a href={href(jobPath(run.id))}>
                <code>{run.id}</code>
              </a>
            ),
          ],
          ["State", (run) => <JobBadge job={run} />],
          ["At step", (run) => (run.status === "Done" ? <span className="muted">–</span> : run.step)],
          ["Attempts", (run) => `${run.attempts} of ${run.max_attempts}`, "num"],
          ["Started", (run) => <Time value={run.started_at} />],
          ["Finished", (run) => <Time value={run.done_at} />],
        ]}
      />
      <nav className="actions pager" aria-label="Pages">
        {before && <a href={href(workflowPath(name))}>Newest</a>}
        {page?.next && <a href={href(workflowPath(name), { before: page.next })}>Older</a>}
      </nav>
    </Page>
  );
}

const Code = ({ name, value }) => (
  <>
    <h3>{name}</h3>
    <Json value={value.trim()} />
  </>
);

function RunButton({ name }) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" className="primary" onClick={() => setOpen(true)}>
        Run
      </button>
      {open && <RunDialog name={name} onClose={() => setOpen(false)} />}
    </>
  );
}

function RunDialog({ name, onClose }) {
  const dialog = useRef(null);
  const heading = useId();
  const [payload, setPayload] = useState("{}");
  const [state, setState] = useState({ busy: false, error: null });
  useEffect(() => dialog.current.showModal(), []);

  const submit = async (event) => {
    event.preventDefault();
    let body;
    try {
      body = { payload: JSON.parse(payload) };
    } catch (error) {
      setState({ busy: false, error: `The payload is not JSON: ${error.message}` });
      return;
    }
    setState({ busy: true, error: null });
    try {
      const { id } = await post("workflows", name, "run", body);
      window.location.hash = href(jobPath(id));
    } catch (error) {
      setState({ busy: false, error: error.message });
    }
  };

  return (
    <dialog ref={dialog} aria-labelledby={heading} onClose={onClose}>
      <form onSubmit={submit}>
        <h2 id={heading} className="dialog-title">
          Run {name}?
        </h2>
        <p>Its steps act for real: they call the APIs and change the database.</p>
        <label>
          Payload (JSON)
          <textarea rows={8} spellCheck={false} value={payload} onChange={(event) => setPayload(event.target.value)} />
        </label>
        {state.error && (
          <p className="alert" role="alert">
            {state.error}
          </p>
        )}
        <div className="actions">
          <button type="button" onClick={() => dialog.current.close()}>
            Cancel
          </button>
          <button type="submit" className="primary" disabled={state.busy}>
            Run
          </button>
        </div>
      </form>
    </dialog>
  );
}

const STATES = {
  running: ["Running", "info"],
  done: ["Done", "good"],
  skipped: ["Skipped", "neutral"],
  failed: ["Failed", "bad"],
};

function duration(step) {
  if (!step.finished_at) return null;
  const ms = Math.max(0, new Date(step.finished_at) - new Date(step.started_at));
  return ms < 1000 ? `${ms} ms` : `${(ms / 1000).toFixed(1)} s`;
}

/** The steps of a run, each with its result or error. */
export function StepRuns({ steps }) {
  return (
    <>
      <h2>Steps</h2>
      <ol className="steps">
        {steps.map((step) => {
          const [label, tone] = STATES[step.status] ?? [step.status, "neutral"];
          return (
            <li key={step.name}>
              <details open={step.status === "failed"}>
                <summary>
                  <strong>{step.name}</strong> <Badge tone={tone}>{label}</Badge>{" "}
                  <span className="muted">
                    {[duration(step), step.attempts > 1 && `${step.attempts} attempts`].filter(Boolean).join(", ")}
                  </span>
                </summary>
                {step.error && <p className="alert">{step.error}</p>}
                {step.status === "done" && <Json value={step.output} />}
              </details>
            </li>
          );
        })}
      </ol>
    </>
  );
}
