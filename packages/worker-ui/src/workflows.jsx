import { lazy, Suspense, useMemo, useState } from "react";
import { api, apiHref, useApi, useLoaded } from "./api.js";
import { examplePayload, findTable } from "./changes.js";
import { Badge, ConfirmButton, formatNumber, JobBadge, Json, Page, PauseButton, Table, Time } from "./components.jsx";
import { kindLabel } from "./kinds.js";
import { href } from "./router.js";
import { RunButton } from "./run.jsx";

const Graph = lazy(() => import("./canvas.jsx"));

const FIELDS = {
  from: "Text (jq)",
  expression: "Expression (jq)",
  query: "Query",
  variables: "Variables (jq)",
  params: "Parameters (jq)",
  body: "Body (jq)",
  statement: "Statement",
  payloads: "Payloads (jq)",
  condition: "Condition (jq)",
  link: "Address (jq)",
  to: "To (jq)",
  cc: "Cc (jq)",
  reply_to: "Reply to (jq)",
  subject: "Subject",
  text: "Text",
  html: "HTML",
  attachments: "Attachments (jq)",
  key: "Key (jq)",
  content: "Content (jq)",
  until: "Until (jq)",
  signal: "Signal (jq)",
};

const workflowPath = (name) => `workflows/${encodeURIComponent(name)}`;
const jobPath = (id) => `jobs/${encodeURIComponent(id)}`;

export function Workflows() {
  const { data, error } = useApi("workflows");
  const options = useLoaded("editor");
  return (
    <Page
      title="Workflows"
      hint="Steps that pass their results on. Made here, through the API or in the configuration file."
      error={error}
      loading={!data}
      actions={
        options.data?.editable && (
          <a className="button primary" href={href("edit")}>
            New workflow
          </a>
        )
      }
    >
      <Table
        label="Workflows"
        rows={data ?? []}
        rowKey={(w) => w.name}
        empty="There are no workflows yet."
        columns={[
          [
            "Workflow",
            (w) => (
              <>
                <a href={href(workflowPath(w.name))}>{w.name}</a> {w.paused && <Badge tone="warn">Paused</Badge>}{" "}
                {w.source === "config" && <Badge title="Changed in the configuration file">Configuration</Badge>}
                {w.description && <div className="muted">{w.description}</div>}
              </>
            ),
            "wrap",
          ],
          ["Steps", (w) => formatNumber(w.steps.length), "num"],
          ["Runs", (w) => formatNumber(w.runs), "num"],
          ["Failed", (w) => <span className={w.failed ? "bad" : "muted"}>{formatNumber(w.failed)}</span>, "num"],
          ["Last run", (w) => <Time value={w.last_run} />],
          [
            "Starts",
            (w) => (
              <>
                {w.on_change && (
                  <div>
                    Changes of <code>{w.on_change}</code>
                  </div>
                )}
                {w.schedule && <code>{w.schedule}</code>}
                {!w.on_change && !w.schedule && <span className="muted">–</span>}
              </>
            ),
          ],
          ["Queue", (w) => <a href={href("jobs", { queue: w.queue })}>{w.queue}</a>],
        ]}
      />
    </Page>
  );
}

export function WorkflowDetail({ id: name, query }) {
  const before = query.get("before") ?? "";
  const version = query.get("version");
  const { data: workflows, error } = useApi("workflows");
  const { data: overview, reload } = useApi("overview");
  const { data: page, error: runsError } = useApi(`${workflowPath(name)}/runs?${new URLSearchParams({ before })}`);
  const workflow = workflows?.find((w) => w.name === name);
  // Again when someone saves another version
  const asked = version ?? workflow?.version;
  const detail = useLoaded(workflow && `${workflowPath(name)}${asked ? `?version=${asked}` : ""}`);
  const target = overview?.targets.find((t) => t.name === name);
  const missing = workflows && !workflow ? "There is no such workflow." : null;
  const old = version && workflow && Number(version) !== workflow.version;
  const definition = detail.data?.definition;
  const change = definition?.on_change;
  const options = useLoaded(change ? "editor" : null);
  const table = change && options.data && findTable(options.data.tables, change.table);
  const example = table ? examplePayload(change, table, options.data.context) : undefined;

  return (
    <Page
      title={name}
      hint={workflow?.description ?? <a href={href("workflows")}>All workflows</a>}
      error={error ?? missing ?? detail.error?.message ?? runsError}
      loading={!workflow}
      actions={
        workflow && (
          <>
            {target && <PauseButton kind="targets" name={name} pause={target.paused} onDone={reload} />}
            <a className="button" href={href("edit", { from: name })}>
              Duplicate
            </a>
            {detail.data?.editable && (
              <a className="button" href={href(`edit/${encodeURIComponent(name)}`)}>
                Edit
              </a>
            )}
            {!old && definition && <RunButton name={name} inputs={definition.inputs} example={example} />}
          </>
        )
      }
    >
      {old && detail.data && (
        <div className="filter">
          Version {version}, saved <Time value={detail.data.created_at} />{" "}
          {detail.data.editable && (
            <ConfirmButton
              label="Restore"
              title={`Go back to version ${version}?`}
              text="It is saved as a new version, which new runs use. The others stay in the list."
              onConfirm={async () => {
                await api(workflowPath(name), "PUT", { definition, version: workflow.version });
                window.location.hash = href(workflowPath(name));
              }}
            />
          )}{" "}
          <a href={href(workflowPath(name))}>Show the newest</a>
        </div>
      )}
      {definition && (
        <Suspense fallback={<div className="canvas" />}>
          <Graph definition={definition} />
        </Suspense>
      )}
      {workflow && !old && (
        <details className="more">
          <summary>Steps as a list</summary>
          <ol className="steps">
            {workflow.steps.map((step) => (
              <li key={step.name}>
                <details>
                  <summary>
                    <strong>{step.name}</strong> <Badge>{kindLabel(step.kind)}</Badge>{" "}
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
        </details>
      )}
      {detail.data?.versions.length > 0 && (
        <details className="more">
          <summary>
            Versions and YAML <span className="muted">({detail.data.versions.length})</span>
          </summary>
          <p>
            <a
              href={apiHref(`${workflowPath(name)}/yaml${version ? `?version=${version}` : ""}`)}
              download={`${name}.yaml`}
            >
              Download as YAML
            </a>
          </p>
          <Table
            label="Versions"
            rows={detail.data.versions}
            rowKey={(v) => v.version}
            columns={[
              ["Version", (v) => <a href={href(workflowPath(name), { version: v.version })}>{v.version}</a>],
              ["Saved", (v) => <Time value={v.created_at} />],
              ["By", (v) => v.created_by ?? <span className="muted">–</span>],
            ]}
          />
          {detail.data.editable && (
            <ConfirmButton
              label="Delete this workflow"
              title={`Delete ${name}?`}
              text="It does not run any more, neither by itself nor from others, and runs that wait will fail. Its finished runs stay for a while."
              onConfirm={async () => {
                await api(workflowPath(name), "DELETE");
                window.location.hash = href("workflows");
              }}
            />
          )}
        </details>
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
          ...(workflow?.version ? [["Version", (run) => run.version, "num"]] : []),
          ["At step", (run) => (run.status === "Done" ? <span className="muted">–</span> : run.step)],
          ["Attempts", (run) => `${run.attempts} of ${run.max_attempts}`, "num"],
          ["Started", (run) => <Time value={run.started_at} />],
          ["Finished", (run) => <Time value={run.waiting ? null : run.done_at} />],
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

const STATES = {
  running: ["Running", "info"],
  waiting: ["Waiting", "info"],
  done: ["Done", "good"],
  skipped: ["Skipped", "neutral"],
  not_reached: ["Not reached", "neutral"],
  failed: ["Failed", "bad"],
};

function duration(step) {
  if (!step.finished_at || step.status === "not_reached") return null;
  const ms = Math.max(0, new Date(step.finished_at) - new Date(step.started_at));
  return ms < 1000 ? `${ms} ms` : `${(ms / 1000).toFixed(1)} s`;
}

/** The steps of a run, each with its result or error. */
export function StepRuns({ job, onSignal }) {
  const { steps, target, version } = job;
  const { data } = useLoaded(target && `${workflowPath(target)}${version ? `?version=${version}` : ""}`);
  const states = useMemo(
    () => Object.fromEntries(steps.map((step) => [step.name, STATES[step.status] ?? [step.status, "neutral"]])),
    [steps],
  );
  return (
    <>
      <h2>Steps</h2>
      {data && (
        <Suspense fallback={<div className="canvas" />}>
          <Graph definition={data.definition} states={states} />
        </Suspense>
      )}
      <ol className="steps">
        {steps.map((step) => {
          const [label, tone] = states[step.name];
          return (
            <li key={step.name}>
              <details open={step.status === "failed" || step.status === "waiting"}>
                <summary>
                  <strong>{step.name}</strong> <Badge tone={tone}>{label}</Badge>{" "}
                  <span className="muted">
                    {[duration(step), step.attempts > 1 && `${step.attempts} attempts`].filter(Boolean).join(", ")}
                  </span>
                </summary>
                {step.error && <p className="alert">{step.error}</p>}
                {step.status === "done" && <Json value={step.output} />}
                {step.status === "waiting" && step.output?.signal && job.waiting && (
                  <Signal name={step.output.signal} onDone={onSignal} />
                )}
                {step.status === "waiting" && step.output?.until && (
                  <p>
                    Goes on <Time value={step.output.until} />.
                  </p>
                )}
              </details>
            </li>
          );
        })}
      </ol>
    </>
  );
}

/** Sends the signal that a run waits for. */
function Signal({ name, onDone }) {
  const [payload, setPayload] = useState("{}");
  const [state, setState] = useState({});
  const submit = async (event) => {
    event.preventDefault();
    let value;
    try {
      value = JSON.parse(payload);
    } catch {
      setState({ error: "The payload is not JSON." });
      return;
    }
    setState({ busy: true });
    try {
      await api(`signals/${encodeURIComponent(name)}`, "POST", { payload: value });
      onDone();
    } catch (error) {
      setState({ error: error.message });
    }
  };
  return (
    <form className="signal" onSubmit={submit}>
      <p>
        Waits for the signal <code>{name}</code>
      </p>
      <input aria-label="Payload (JSON)" value={payload} onChange={(event) => setPayload(event.target.value)} />
      <button type="submit" disabled={state.busy}>
        Send it now
      </button>
      {state.error && <p className="bad">{state.error}</p>}
    </form>
  );
}
