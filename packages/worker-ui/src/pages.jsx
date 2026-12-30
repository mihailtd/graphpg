import { useEffect, useState } from "react";
import { post, useApi } from "./api.js";
import {
  Badge,
  ConfirmButton,
  formatNumber,
  JobBadge,
  Json,
  Page,
  PauseButton,
  PausedBadge,
  Table,
  Time,
} from "./components.jsx";
import { href } from "./router.js";
import { StepRuns } from "./workflows.jsx";

const waiting = (jobs) => (jobs.Pending ?? 0) + (jobs.Queued ?? 0);
const failed = (jobs) => (jobs.Failed ?? 0) + (jobs.Killed ?? 0);
const sum = (queues, count) => queues.reduce((total, queue) => total + count(queue), 0);

const Count = ({ value, to }) => (value ? <a href={to}>{formatNumber(value)}</a> : <span className="muted">0</span>);

function queueColumns(reload) {
  return [
    [
      "Queue",
      (q) => (
        <>
          <a href={href("jobs", { queue: q.name })}>{q.name}</a> <PausedBadge pause={q.paused} />
          {!q.configured && <Badge title="Not in the configuration of this process">Not configured here</Badge>}
        </>
      ),
    ],
    [
      "Waiting",
      (q) => <Count value={waiting(q.jobs)} to={href("jobs", { queue: q.name, status: "Pending" })} />,
      "num",
    ],
    ["Running", (q) => <Count value={q.jobs.Running} to={href("jobs", { queue: q.name, status: "Running" })} />, "num"],
    [
      "At a step",
      (q) => <Count value={q.jobs.Waiting} to={href("jobs", { queue: q.name, status: "Waiting" })} />,
      "num",
    ],
    ["Done", (q) => <Count value={q.jobs.Done} to={href("jobs", { queue: q.name, status: "Done" })} />, "num"],
    ["Retrying", (q) => <Count value={q.jobs.Failed} to={href("jobs", { queue: q.name, status: "Failed" })} />, "num"],
    ["Failed", (q) => <Count value={q.jobs.Killed} to={href("jobs", { queue: q.name, status: "Killed" })} />, "num"],
    ["Workers", (q) => (q.workers ? formatNumber(q.workers) : <Badge tone="warn">None</Badge>), "num"],
    [
      "Actions",
      (q) => (
        <div className="actions">
          {failed(q.jobs) > 0 && <ReplayQueue queue={q.name} onDone={reload} />}
          <PauseButton kind="queues" name={q.name} pause={q.paused} onDone={reload} />
        </div>
      ),
      "end",
    ],
  ];
}

const REPLAY_LIMIT = 100;

function ReplayQueue({ queue, onDone }) {
  return (
    <ConfirmButton
      label="Replay failed"
      title={`Replay failed jobs of ${queue}?`}
      text={`Runs up to ${REPLAY_LIMIT} failed jobs again, oldest first, with all their attempts. Cancelled jobs stay cancelled.`}
      onConfirm={async () => {
        const { replayed } = await post("queues", queue, `replay?limit=${REPLAY_LIMIT}`);
        onDone();
        return replayed === 1 ? "1 job will run again." : `${formatNumber(replayed)} jobs will run again.`;
      }}
    />
  );
}

const Stat = ({ label, value, to, tone }) => (
  <a className="stat" href={to}>
    <span className="muted">{label}</span>
    <strong className={value ? tone : undefined}>{formatNumber(value)}</strong>
  </a>
);

export function Overview() {
  const { data, error, reload } = useApi("overview");
  const queues = data?.queues ?? [];
  const paused = [...queues, ...(data?.targets ?? [])].filter((item) => item.paused).length;
  return (
    <Page title="Overview" error={error} loading={!data}>
      <div className="stats">
        <Stat label="Waiting" value={sum(queues, (q) => waiting(q.jobs))} to={href("jobs", { status: "Pending" })} />
        <Stat
          label="Running"
          value={sum(queues, (q) => q.jobs.Running ?? 0)}
          to={href("jobs", { status: "Running" })}
        />
        <Stat
          label="Waiting at a step"
          value={sum(queues, (q) => q.jobs.Waiting ?? 0)}
          to={href("jobs", { status: "Waiting" })}
        />
        <Stat
          label="Retrying"
          value={sum(queues, (q) => q.jobs.Failed ?? 0)}
          to={href("jobs", { status: "Failed" })}
          tone="warn"
        />
        <Stat
          label="Failed"
          value={sum(queues, (q) => q.jobs.Killed ?? 0)}
          to={href("jobs", { status: "Killed" })}
          tone="bad"
        />
        <Stat
          label="Paused"
          value={paused}
          to={href(queues.some((q) => q.paused) ? "queues" : "targets")}
          tone="warn"
        />
      </div>
      <h2>Queues</h2>
      <Table label="Queues" columns={queueColumns(reload)} rows={queues} rowKey={(q) => q.name} empty="No queues." />
    </Page>
  );
}

export function Queues() {
  const { data, error, reload } = useApi("overview");
  return (
    <Page title="Queues" hint="Counts cover the jobs still in the database." error={error} loading={!data}>
      <Table
        label="Queues"
        columns={queueColumns(reload)}
        rows={data?.queues ?? []}
        rowKey={(q) => q.name}
        empty="No queues."
      />
    </Page>
  );
}

export function Targets() {
  const { data, error, reload } = useApi("overview");
  const kinds = { http: "HTTP webhook", sql: "SQL statement", workflow: "Workflow" };
  return (
    <Page title="Targets" hint="What jobs call when they run." error={error} loading={!data}>
      <Table
        label="Targets"
        rows={data?.targets ?? []}
        rowKey={(t) => t.name}
        empty="No targets are configured."
        columns={[
          [
            "Target",
            (t) => (
              <>
                {t.kind === "workflow" ? (
                  <a href={href(`workflows/${encodeURIComponent(t.name)}`)}>{t.name}</a>
                ) : (
                  t.name
                )}{" "}
                <PausedBadge pause={t.paused} />
              </>
            ),
          ],
          ["Type", (t) => kinds[t.kind] ?? <Badge>Not configured here</Badge>],
          ["Queue", (t) => t.queue && <a href={href("jobs", { queue: t.queue })}>{t.queue}</a>],
          [
            "Actions",
            (t) => (
              <div className="actions">
                <PauseButton kind="targets" name={t.name} pause={t.paused} onDone={reload} />
              </div>
            ),
            "end",
          ],
        ]}
      />
      {data?.paused_flags.length > 0 && (
        <>
          <h2>Paused flags</h2>
          <Table
            label="Paused flags"
            rows={data.paused_flags}
            rowKey={(f) => f.flag}
            columns={[
              ["Flag", (f) => <code>{f.flag}</code>],
              ["Since", (f) => <Time value={f.paused_at} />],
              ["Reason", (f) => f.reason ?? <span className="muted">–</span>],
              [
                "Actions",
                (f) => (
                  <div className="actions">
                    <PauseButton kind="flags" name={f.flag} pause={f} onDone={reload} />
                  </div>
                ),
                "end",
              ],
            ]}
          />
        </>
      )}
    </Page>
  );
}

const STATUSES = [
  ["", "All states"],
  ["Pending", "Waiting or scheduled"],
  ["Queued", "Picked up"],
  ["Running", "Running"],
  ["Waiting", "Waiting at a step"],
  ["Done", "Done"],
  ["Failed", "Retrying"],
  ["Killed", "Failed or cancelled"],
];

export function Jobs({ query }) {
  const filter = { queue: query.get("queue") ?? "", status: query.get("status") ?? "" };
  const before = query.get("before") ?? "";
  const { data: overview } = useApi("overview");
  const { data, error } = useApi(`jobs?${new URLSearchParams({ ...filter, before })}`);
  const go = (changes) => {
    window.location.hash = href("jobs", { ...filter, ...changes });
  };
  const queues = new Set((overview?.queues ?? []).map((q) => q.name));
  if (filter.queue) queues.add(filter.queue);

  return (
    <Page
      title="Jobs"
      hint="Newest first."
      error={error}
      loading={!data}
      actions={
        <>
          <select aria-label="Queue" value={filter.queue} onChange={(event) => go({ queue: event.target.value })}>
            <option value="">All queues</option>
            {[...queues].map((name) => (
              <option key={name}>{name}</option>
            ))}
          </select>
          <select aria-label="State" value={filter.status} onChange={(event) => go({ status: event.target.value })}>
            {STATUSES.map(([value, label]) => (
              <option key={value} value={value}>
                {label}
              </option>
            ))}
          </select>
        </>
      }
    >
      <Table
        label="Jobs"
        rows={data?.jobs ?? []}
        rowKey={(job) => job.id}
        empty="No jobs match."
        columns={[
          [
            "Job",
            (job) => (
              <a href={href(`jobs/${encodeURIComponent(job.id)}`)}>
                <code>{job.id}</code>
              </a>
            ),
          ],
          ["State", (job) => <JobBadge job={job} />],
          ...(filter.queue ? [] : [["Queue", (job) => job.queue]]),
          ["Target", (job) => job.target ?? <span className="muted">–</span>],
          ["Attempts", (job) => `${job.attempts} of ${job.max_attempts}`, "num"],
          ["Run at", (job) => <Time value={job.run_at} />],
          ["Finished", (job) => <Time value={job.waiting ? null : job.done_at} />],
        ]}
      />
      <nav className="actions pager" aria-label="Pages">
        {before && <a href={href("jobs", filter)}>Newest</a>}
        {data?.next && <a href={href("jobs", { ...filter, before: data.next })}>Older</a>}
      </nav>
    </Page>
  );
}

const Field = ({ name, children }) => (
  <div>
    <dt>{name}</dt>
    <dd>{children || <span className="muted">–</span>}</dd>
  </div>
);

const TraceLink = ({ trace, className, children = "View trace" }) => (
  <a href={trace.url} className={className} target="_blank" rel="noreferrer" title={trace.id}>
    {children}
  </a>
);

export function JobDetail({ id }) {
  const { data: job, error, reload } = useApi(`jobs/${encodeURIComponent(id)}`);
  const canCancel =
    job && !job.cancelled && ["Pending", "Failed"].includes(job.status) && job.attempts < job.max_attempts;
  const canReplay = job && ["Failed", "Killed"].includes(job.status);
  return (
    <Page
      title={
        <>
          Job <code>{id}</code>
        </>
      }
      hint={<a href={href("jobs")}>All jobs</a>}
      error={error}
      loading={!job}
      actions={
        <>
          {job?.trace?.url && <TraceLink trace={job.trace} className="button" />}
          {canCancel ? (
            <ConfirmButton
              label="Cancel"
              title="Cancel this job?"
              text="It does not run any more. What it did so far stays."
              onConfirm={async () => {
                await post("jobs", id, "cancel");
                reload();
              }}
            />
          ) : (
            canReplay && (
              <ConfirmButton
                label="Replay"
                title="Replay this job?"
                text={
                  job.steps
                    ? "It continues now, with all its attempts. Requests and statements that succeeded are not repeated."
                    : "It runs again now, with all its attempts."
                }
                className="primary"
                onConfirm={async () => {
                  await post("jobs", id, "replay");
                  reload();
                }}
              />
            )
          )}
        </>
      }
    >
      {job && (
        <>
          <JobBadge job={job} />
          <dl>
            <Field name="Queue">
              <a href={href("jobs", { queue: job.queue })}>{job.queue}</a>
            </Field>
            <Field name="Target">
              {job.steps ? <a href={href(`workflows/${encodeURIComponent(job.target)}`)}>{job.target}</a> : job.target}
            </Field>
            <Field name="Attempts">{`${job.attempts} of ${job.max_attempts}`}</Field>
            <Field name="Priority">{`${job.priority}`}</Field>
            <Field name="Run at">
              <Time value={job.run_at} />
            </Field>
            <Field name="Started">
              <Time value={job.started_at} />
            </Field>
            <Field name="Finished">
              <Time value={job.waiting ? null : job.done_at} />
            </Field>
            <Field name="Worker">{job.worker && <code>{job.worker}</code>}</Field>
            <Field name="Key">{job.idempotency_key && <code>{job.idempotency_key}</code>}</Field>
            <Field name="Flags">{job.flags.join(", ")}</Field>
            <Field name="Logs">
              <a href={href("logs", { job: job.id })}>Logs of this job</a>
            </Field>
            <Field name="Trace">
              {job.trace && (job.trace.url ? <TraceLink trace={job.trace} /> : <code>{job.trace.id}</code>)}
            </Field>
            <Field name="User">{job.user}</Field>
            <Field name="Started by">
              {job.origin_trace &&
                (job.origin_trace.url ? (
                  <TraceLink trace={job.origin_trace}>Trace of the request</TraceLink>
                ) : (
                  <code>{job.origin_trace.id}</code>
                ))}
            </Field>
          </dl>
          {job.steps && <StepRuns job={job} onSignal={reload} />}
          <h2>Payload</h2>
          <Json value={job.payload ?? null} />
          {job.result !== null && !job.waiting && (
            <>
              <h2>{job.result?.Err === undefined ? "Result" : "Error"}</h2>
              <Json value={job.result?.Err ?? job.result?.Ok ?? job.result} />
            </>
          )}
        </>
      )}
    </Page>
  );
}

const TargetName = ({ name, workflows }) =>
  workflows?.some((workflow) => workflow.name === name) ? (
    <a href={href(`workflows/${encodeURIComponent(name)}`)}>{name}</a>
  ) : (
    name
  );

const JOB_STATUS = { Pending: "Waiting", Queued: "Waiting", Failed: "Retrying", Killed: "Failed" };

export function Schedules() {
  const { data, error } = useApi("schedules");
  const { data: workflows } = useApi("workflows");
  return (
    <Page title="Schedules" hint="Of the configuration file, and of workflows." error={error} loading={!data}>
      <Table
        label="Schedules"
        rows={data ?? []}
        rowKey={(s) => s.name}
        empty="No schedules are configured."
        columns={[
          [
            "Schedule",
            (s) => (
              <>
                {s.name.replace(/^workflow:/, "")} {s.paused && <Badge tone="warn">Paused</Badge>}
              </>
            ),
          ],
          [
            "Timing",
            (s) => (
              <>
                <code>{s.cron}</code> <span className="muted">{s.timezone}</span>
              </>
            ),
          ],
          ["Target", (s) => <TargetName name={s.target} workflows={workflows} />],
          ["Queue", (s) => <a href={href("jobs", { queue: s.queue })}>{s.queue}</a>],
          [
            "Last run",
            (s) => (
              <>
                <Time value={s.last_run} />{" "}
                {s.last_job && (
                  <a href={href(`jobs/${encodeURIComponent(s.last_job.id)}`)}>
                    {JOB_STATUS[s.last_job.status] ?? s.last_job.status}
                  </a>
                )}
              </>
            ),
          ],
          ["Next run", (s) => <Time value={s.next_run} />],
          ["Missed runs", (s) => (s.catch_up === "latest" ? "Runs the latest" : "Skipped")],
        ]}
      />
    </Page>
  );
}

export function Workers() {
  const { data, error } = useApi("workers");
  return (
    <Page
      title="Workers"
      hint="Every process has one worker for each of its queues. Stopped workers stay listed for a day."
      error={error}
      loading={!data}
    >
      <Table
        label="Workers"
        rows={data ?? []}
        rowKey={(w) => w.id}
        empty="No worker was seen in the last day."
        columns={[
          ["State", (w) => <Badge tone={w.alive ? "good" : "neutral"}>{w.alive ? "Alive" : "Stopped"}</Badge>],
          ["Queue", (w) => <a href={href("jobs", { queue: w.queue })}>{w.queue}</a>],
          ["Running jobs", (w) => formatNumber(w.running), "num"],
          ["Last seen", (w) => <Time value={w.last_seen} />],
          ["Worker", (w) => <code>{w.id}</code>],
        ]}
      />
    </Page>
  );
}

const LEVELS = [
  ["", "All levels"],
  ["INFO", "Info and above"],
  ["WARN", "Warnings and errors"],
  ["ERROR", "Errors"],
];
const TONES = { ERROR: "bad", WARN: "warn", INFO: "info" };
const clock = new Intl.DateTimeFormat(undefined, { dateStyle: "short", timeStyle: "medium" });

function Search({ value, onChange }) {
  const [text, setText] = useState(value);
  useEffect(() => setText(value), [value]);
  return (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        onChange(text.trim());
      }}
    >
      <input
        type="search"
        aria-label="Search"
        placeholder="Search, then Enter"
        value={text}
        onChange={(event) => setText(event.target.value)}
      />
    </form>
  );
}

const LogFields = ({ fields }) =>
  Object.entries(fields)
    .filter(([name]) => name !== "task_id" && name !== "job_id")
    .map(([name, value]) => (
      <span key={name} className="field">
        <span className="muted">{name}</span> {typeof value === "string" ? value : JSON.stringify(value)}
      </span>
    ));

export function Logs({ query }) {
  const filter = {
    level: query.get("level") ?? "",
    search: query.get("search") ?? "",
    job: query.get("job") ?? "",
  };
  const before = query.get("before") ?? "";
  const { data: overview } = useApi("overview");
  const { data, error } = useApi(`logs?${new URLSearchParams({ ...filter, before })}`);
  const go = (changes) => {
    window.location.hash = href("logs", { ...filter, ...changes });
  };
  return (
    <Page
      title="Logs"
      hint={
        overview && !overview.stores_logs
          ? "This process does not store its logs (telemetry.logs.store.enabled)."
          : "Of all containers, newest first. Kept for a short time only."
      }
      error={error}
      loading={!data}
      actions={
        <>
          <Search value={filter.search} onChange={(search) => go({ search })} />
          <select aria-label="Level" value={filter.level} onChange={(event) => go({ level: event.target.value })}>
            {LEVELS.map(([value, label]) => (
              <option key={value} value={value}>
                {label}
              </option>
            ))}
          </select>
        </>
      }
    >
      {filter.job && (
        <p className="filter">
          Only job <code>{filter.job}</code>{" "}
          <button type="button" onClick={() => go({ job: "" })}>
            Show all
          </button>
        </p>
      )}
      <Table
        label="Logs"
        rows={data?.logs ?? []}
        rowKey={(log) => log.id}
        empty="No logs match."
        columns={[
          ["Time", (log) => <time dateTime={log.at}>{clock.format(new Date(log.at))}</time>],
          ["Level", (log) => <Badge tone={TONES[log.level]}>{log.level}</Badge>],
          [
            "Message",
            (log) => (
              <>
                {log.message} <LogFields fields={log.fields} />
              </>
            ),
            "wrap",
          ],
          [
            "Job",
            (log) =>
              log.job_id && (
                <a href={href(`jobs/${encodeURIComponent(log.job_id)}`)} title={log.job_id}>
                  <code>…{log.job_id.slice(-8)}</code>
                </a>
              ),
          ],
          ["Container", (log) => <code>{log.instance}</code>],
        ]}
      />
      <nav className="actions pager" aria-label="Pages">
        {before && <a href={href("logs", filter)}>Newest</a>}
        {data?.next && <a href={href("logs", { ...filter, before: data.next })}>Older</a>}
      </nav>
    </Page>
  );
}
