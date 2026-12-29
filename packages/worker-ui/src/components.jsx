import { useEffect, useId, useRef, useState } from "react";
import { post } from "./api.js";

const absolute = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "medium" });
const relative = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });
const number = new Intl.NumberFormat();

export const formatNumber = (value) => number.format(value ?? 0);

function fromNow(date) {
  const seconds = Math.round((date - Date.now()) / 1000);
  for (const [unit, size] of [
    ["day", 86400],
    ["hour", 3600],
    ["minute", 60],
  ]) {
    if (Math.abs(seconds) >= size) return relative.format(Math.trunc(seconds / size), unit);
  }
  return relative.format(seconds, "second");
}

/** A moment, as "5 minutes ago"; hovering shows the date and time. */
export function Time({ value }) {
  if (!value) return <span className="muted">–</span>;
  const date = new Date(value);
  return (
    <time dateTime={value} title={absolute.format(date)}>
      {fromNow(date)}
    </time>
  );
}

/** What a job's state means to a person, and its colour. */
export function jobState(job) {
  if (job.cancelled) return ["Cancelled", "neutral"];
  if (job.waiting) return ["Waits at a step", "info"];
  if (job.status === "Failed" && job.attempts < job.max_attempts) return ["Retrying", "warn"];
  if (job.status === "Failed" || job.status === "Killed") return ["Failed", "bad"];
  if (job.status === "Done") return ["Done", "good"];
  if (job.status === "Running") return ["Running", "info"];
  if (job.status === "Pending" && new Date(job.run_at) > Date.now()) return ["Scheduled", "neutral"];
  return ["Waiting", "neutral"];
}

export function Badge({ tone = "neutral", title, children }) {
  return (
    <span className={`badge ${tone}`} title={title}>
      {children}
    </span>
  );
}

export function JobBadge({ job }) {
  const [label, tone] = jobState(job);
  return <Badge tone={tone}>{label}</Badge>;
}

export const Json = ({ value }) => <pre>{typeof value === "string" ? value : JSON.stringify(value, null, 2)}</pre>;

export function PausedBadge({ pause }) {
  if (!pause) return null;
  const since = `Paused ${absolute.format(new Date(pause.paused_at))}`;
  return (
    <Badge tone="warn" title={pause.reason ? `${since}: ${pause.reason}` : since}>
      Paused
    </Badge>
  );
}

export function Page({ title, hint, actions, error, loading, children }) {
  return (
    <main>
      <header className="page-header">
        <div>
          <h1>{title}</h1>
          {hint && <p className="muted">{hint}</p>}
        </div>
        {actions && <div className="actions">{actions}</div>}
      </header>
      {error && (
        <p className="alert" role="alert">
          {error}
        </p>
      )}
      {loading && !error ? <p className="muted">Loading…</p> : children}
    </main>
  );
}

/** `columns`: `[title, cell(row), className]`. */
export function Table({ label, columns, rows, rowKey, empty }) {
  if (rows.length === 0) return <p className="empty">{empty}</p>;
  return (
    // biome-ignore lint/a11y/noNoninteractiveTabindex: a region that scrolls must be reachable by keyboard
    <section className="table" aria-label={label} tabIndex={0}>
      <table>
        <thead>
          <tr>
            {columns.map(([title, , className]) => (
              <th key={title} className={className} scope="col">
                {title}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={rowKey(row)}>
              {columns.map(([title, cell, className]) => (
                <td key={title} className={className}>
                  {cell(row)}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </section>
  );
}

/** A button that asks before it acts. `onConfirm(reason)` may answer with a message to show. */
export function ConfirmButton({ label, title, text, askReason = false, className, onConfirm }) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" className={className} onClick={() => setOpen(true)}>
        {label}
      </button>
      {open && <Confirm {...{ label, title, text, askReason, onConfirm }} onClose={() => setOpen(false)} />}
    </>
  );
}

function Confirm({ label, title, text, askReason, onConfirm, onClose }) {
  const dialog = useRef(null);
  const heading = useId();
  const [reason, setReason] = useState("");
  const [state, setState] = useState({ busy: false, error: null, done: null });

  useEffect(() => dialog.current.showModal(), []);

  const submit = async (event) => {
    event.preventDefault();
    setState({ busy: true, error: null, done: null });
    try {
      const done = await onConfirm(reason.trim() || null);
      if (done) setState({ busy: false, error: null, done });
      else dialog.current?.close();
    } catch (error) {
      setState({ busy: false, error: error.message, done: null });
    }
  };

  return (
    <dialog ref={dialog} aria-labelledby={heading} onClose={onClose}>
      <form onSubmit={submit}>
        <h2 id={heading} className="dialog-title">
          {title}
        </h2>
        <p>{state.done ?? text}</p>
        {askReason && !state.done && (
          <label>
            Reason (optional)
            <input value={reason} onChange={(event) => setReason(event.target.value)} maxLength={200} />
          </label>
        )}
        {state.error && (
          <p className="alert" role="alert">
            {state.error}
          </p>
        )}
        <div className="actions">
          <button type="button" onClick={() => dialog.current.close()}>
            {state.done ? "Close" : "Cancel"}
          </button>
          {!state.done && (
            <button type="submit" className="primary" disabled={state.busy}>
              {label}
            </button>
          )}
        </div>
      </form>
    </dialog>
  );
}

const EFFECT = {
  queues: "Jobs of this queue wait until you resume it. Jobs already running finish.",
  targets: "Jobs for this target wait until you resume it. Jobs already running finish.",
};

/** Pauses or resumes a queue or a target (`kind`: "queues", "targets"). */
export function PauseButton({ kind, name, pause, onDone }) {
  const act = (action) => async (reason) => {
    await post(kind, name, action, action === "pause" ? { reason } : undefined);
    onDone();
  };
  return pause ? (
    <ConfirmButton
      label="Resume"
      title={`Resume ${name}?`}
      text="Waiting jobs start again. It can take until their next check, 30 seconds by default."
      onConfirm={act("resume")}
    />
  ) : (
    <ConfirmButton
      label="Pause"
      title={`Pause ${name}?`}
      text={EFFECT[kind]}
      askReason={true}
      onConfirm={act("pause")}
    />
  );
}
