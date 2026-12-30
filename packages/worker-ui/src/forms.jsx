// The forms of the editor: one for each kind of step, and one for the workflow.
import { useId, useState } from "react";
import { findTable, OPERATIONS, tableName } from "./changes.js";
import { Code } from "./code.jsx";
import { EXITS } from "./graph.js";
import { operations, useSchema, variablesOf, writeOperation } from "./graphql.js";
import { KINDS, WITH_RIGHTS } from "./kinds.js";
import { readValue, writeValue } from "./values.js";

/** `value` without the field when that is empty and not required. */
function set(object, name, value, required = false) {
  const next = { ...object, [name]: value };
  if (!required && (value === "" || value === undefined || value === null)) delete next[name];
  return next;
}

function Field({ label, hint, problem, children }) {
  const id = useId();
  return (
    <div className="form-field">
      <label htmlFor={id}>{label}</label>
      {children(id)}
      {problem && <p className="bad">{problem}</p>}
      {hint && <p className="hint">{hint}</p>}
    </div>
  );
}

const Text = ({ id, value, onChange, ...props }) => (
  <input id={id} value={value ?? ""} onChange={(event) => onChange(event.target.value)} spellCheck={false} {...props} />
);

function Select({ id, value, onChange, options, missing = "not configured" }) {
  const all = options.map((option) => (Array.isArray(option) ? option : [option, option]));
  return (
    <select id={id} value={value ?? all[0]?.[0] ?? ""} onChange={(event) => onChange(event.target.value)}>
      {value !== undefined && value !== "" && !all.some(([key]) => key === value) && (
        <option value={value}>
          {value} ({missing})
        </option>
      )}
      {all.map(([key, label]) => (
        <option key={key} value={key}>
          {label}
        </option>
      ))}
    </select>
  );
}

function Switch({ label, value, onChange }) {
  return (
    <label className="switch">
      <input type="checkbox" checked={value ?? false} onChange={(event) => onChange(event.target.checked)} />
      {label}
    </label>
  );
}

/** Text that only counts once it is `valid`, and when the field is left. */
function Committed({ id, value, onCommit, check, ...props }) {
  const [draft, setDraft] = useState(null);
  const problem = draft === null || draft === value ? null : check(draft);
  const commit = () => {
    if (draft !== null && draft !== value && !problem) onCommit(draft);
    setDraft(null);
  };
  return (
    <>
      <Text
        id={id}
        value={draft ?? value}
        onChange={setDraft}
        onBlur={commit}
        onKeyDown={(event) => event.key === "Enter" && commit()}
        {...props}
      />
      {problem && <p className="bad">{problem}</p>}
    </>
  );
}

/** Rows of fields, such as headers. `columns`: `[name, placeholder]` or a function that draws one. */
function Rows({ label, rows, empty, onChange, children }) {
  const update = (at, row) => onChange(rows.map((other, n) => (n === at ? row : other)));
  return (
    <fieldset className="rows">
      <legend>{label}</legend>
      {rows.map((row, n) => (
        // biome-ignore lint/suspicious/noArrayIndexKey: rows have nothing else, and keep their order
        <div key={n} className="row">
          {children(row, (changes) => update(n, { ...row, ...changes }))}
          <button type="button" aria-label="Remove" onClick={() => onChange(rows.filter((_, at) => at !== n))}>
            ✕
          </button>
        </div>
      ))}
      <button type="button" onClick={() => onChange([...rows, empty])}>
        Add
      </button>
    </fieldset>
  );
}

function Headers({ label, value = {}, onChange }) {
  // Kept as rows, since two of them can have the same name while one is typed
  const [rows, setRows] = useState(() => Object.entries(value).map(([name, content]) => ({ name, content })));
  const change = (rows) => {
    setRows(rows);
    const headers = Object.fromEntries(rows.filter((row) => row.name).map((row) => [row.name, row.content]));
    onChange(Object.keys(headers).length > 0 ? headers : undefined);
  };
  return (
    <Rows label={label} rows={rows} empty={{ name: "", content: "" }} onChange={change}>
      {(row, update) => (
        <>
          <Text value={row.name} aria-label="Name" placeholder="accept" onChange={(name) => update({ name })} />
          <Text
            value={row.content}
            aria-label="Value"
            placeholder="application/json"
            onChange={(content) => update({ content })}
          />
        </>
      )}
    </Rows>
  );
}

const ESCAPES = { "\n": "\\n", "\r": "\\r", "\t": "\\t" };
const escaped = (text) => text.replace(/[\n\r\t]/g, (character) => ESCAPES[character]);
const unescaped = (text) => text.replace(/\\([nrt])/g, (_, letter) => ({ n: "\n", r: "\r", t: "\t" })[letter]);

const FORMATS = {
  json: ["JSON", { type: "json" }],
  csv: ["CSV", { type: "csv" }],
  delimited: ["Separated values", { type: "delimited", separators: ["|"] }],
  fixed_width: ["Columns of a fixed width", { type: "fixed_width", columns: [{ name: "", start: 1, length: 1 }] }],
  xml: ["XML", { type: "xml" }],
};

function Format({ value, onChange, problem }) {
  const change = (name, next) => onChange(set(value, name, next));
  return (
    <>
      <Field label="Format" problem={problem}>
        {(id) => (
          <Select
            id={id}
            value={value.type}
            options={Object.entries(FORMATS).map(([key, [label]]) => [key, label])}
            onChange={(type) => onChange(FORMATS[type][1])}
          />
        )}
      </Field>
      {value.type === "csv" && (
        <>
          <Field label="Separator">
            {(id) => (
              <Text
                id={id}
                value={escaped(value.delimiter ?? ",")}
                onChange={(text) => unescaped(text).length === 1 && change("delimiter", unescaped(text))}
                onFocus={(event) => event.target.select()}
              />
            )}
          </Field>
          <Switch
            label="The first line has the names"
            value={value.header ?? true}
            onChange={(header) => onChange({ ...value, header })}
          />
        </>
      )}
      {value.type === "delimited" && (
        <>
          <Rows
            label="Separators, from the outside in"
            rows={value.separators.map((text) => ({ text }))}
            empty={{ text: "" }}
            onChange={(rows) =>
              onChange({
                ...value,
                separators: rows.map((row) => row.text),
              })
            }
          >
            {({ text }, update) => (
              <Text
                value={escaped(text)}
                aria-label="Separator"
                onChange={(text) => update({ text: unescaped(text) })}
              />
            )}
          </Rows>
          <Field label="Rows end with" hint="Any line ending if it is empty.">
            {(id) => (
              <Text
                id={id}
                value={escaped(value.row_separator ?? "")}
                onChange={(text) => change("row_separator", unescaped(text))}
              />
            )}
          </Field>
          <Switch
            label="Group the rows by their first field"
            value={value.key_by_first}
            onChange={(on) => change("key_by_first", on || undefined)}
          />
        </>
      )}
      {value.type === "fixed_width" && (
        <Rows
          label="Columns: name, first character, length"
          rows={value.columns}
          empty={{ name: "", start: 1, length: 1 }}
          onChange={(columns) => onChange({ ...value, columns })}
        >
          {(column, update) => (
            <>
              <Text value={column.name} aria-label="Name" onChange={(name) => update({ name })} />
              {["start", "length"].map((name) => (
                <Text
                  key={name}
                  type="number"
                  min="1"
                  aria-label={name}
                  value={column[name]}
                  onChange={(text) => update({ [name]: Math.max(1, Math.trunc(Number(text))) })}
                />
              ))}
            </>
          )}
        </Rows>
      )}
      {value.type === "xml" && (
        <Field label="Always lists" hint="Elements that can be there more than once, separated by commas.">
          {(id) => (
            <Text
              id={id}
              value={(value.lists ?? []).join(",")}
              onChange={(text) => change("lists", text ? text.split(",").map((name) => name.trim()) : undefined)}
            />
          )}
        </Field>
      )}
    </>
  );
}

/** Writes a query for a field of the schema. */
function QueryStart({ schema, onWrite }) {
  const list = useId();
  const all = operations(schema);
  const [text, setText] = useState("");
  const chosen = all.find((field) => `${field.operation} ${field.name}` === text);
  return (
    <div className="query-start">
      <input
        list={list}
        value={text}
        aria-label="Query or mutation of the API"
        placeholder="Start from a query or mutation"
        onChange={(event) => setText(event.target.value)}
      />
      <datalist id={list}>
        {all.map((field) => (
          <option key={`${field.operation} ${field.name}`} value={`${field.operation} ${field.name}`}>
            {field.description}
          </option>
        ))}
      </datalist>
      <button
        type="button"
        disabled={!chosen}
        onClick={() => {
          onWrite(writeOperation(schema, chosen.operation, chosen.name));
          setText("");
        }}
      >
        Write it
      </button>
    </div>
  );
}

function Query({ step, field, options, problem, onChange, onInputs }) {
  const endpoint = step.endpoint ?? options.graphql[0];
  const { schema, error, reload } = useSchema(endpoint);
  const variables = variablesOf(step.query ?? "");
  const write = (query) => onChange({ ...step, query });
  return (
    <div className="form-field">
      <span className="label">{field.label}</span>
      {schema && <QueryStart schema={schema} onWrite={write} />}
      <Code kind="graphql" label={field.label} value={step.query ?? ""} schema={schema} onChange={write} />
      {problem && <p className="bad">{problem}</p>}
      {error && (
        <p className="hint">
          No help from the schema: {error}{" "}
          <button type="button" className="link" onClick={reload}>
            Try again
          </button>
        </p>
      )}
      {schema && (
        <p className="hint">
          Ctrl+Space shows what the API has.{" "}
          <button type="button" className="link" onClick={reload}>
            Reload the schema
          </button>
        </p>
      )}
      {variables?.length > 0 && (
        <button type="button" onClick={() => onInputs(variables)}>
          Make inputs of the variables: {variables.map((variable) => variable.name).join(", ")}
        </button>
      )}
    </div>
  );
}

function StepField({ field, step, options, data, problem, onChange }) {
  const value = step[field.name];
  const change = (next) => onChange(set(step, field.name, next, field.required));
  switch (field.type) {
    case "jq":
    case "template":
    case "sql":
      return (
        <div className="form-field">
          <span className="label">
            {field.label} {field.type === "jq" && <abbr title="An expression in the language of jq">jq</abbr>}
          </span>
          <Code
            kind={field.type}
            label={field.label}
            value={value ?? ""}
            data={data}
            placeholder={field.placeholder}
            onChange={change}
          />
          {problem && <p className="bad">{problem}</p>}
          {field.hint && <p className="hint">{field.hint}</p>}
        </div>
      );
    case "switch":
      return <Switch label={field.label} value={value} onChange={change} />;
    case "headers":
      return (
        <>
          <Headers label={field.label} value={value} onChange={change} />
          <p className="hint">{field.hint}</p>
        </>
      );
    case "format":
      return <Format value={value} onChange={change} problem={problem} />;
    case "connection": {
      const names = options[field.section];
      // With a single one there is nothing to choose, but it can be the one that is missing
      const none = field.none ?? (names.length === 1 ? `${names[0]} (the only one)` : "Choose…");
      return (
        <Field label={field.label} hint={field.hint} problem={problem}>
          {(id) => (
            <Select
              id={id}
              value={value ?? ""}
              onChange={change}
              options={[["", names.length === 0 ? "None is configured" : none], ...names]}
            />
          )}
        </Field>
      );
    }
    case "target":
      return (
        <Field label={field.label} hint={field.hint} problem={problem}>
          {(id) => (
            <Select
              id={id}
              value={value}
              options={[["", "Choose…"], ...options.targets]}
              onChange={(next) => onChange({ ...step, [field.name]: next })}
            />
          )}
        </Field>
      );
    case "select":
      return (
        <Field label={field.label} hint={field.hint} problem={problem}>
          {(id) => <Select id={id} value={value} options={field.options} onChange={change} />}
        </Field>
      );
    default:
      return (
        <Field label={field.label} hint={field.hint} problem={problem}>
          {(id) => <Text id={id} value={value} placeholder={field.placeholder} onChange={change} />}
        </Field>
      );
  }
}

/** Where the step comes in the graph, for those who do not drag lines. */
function RunsAfter({ node, nodes, edges, blocked, onConnect, onDisconnect }) {
  const name = (id) => nodes.find((other) => other.id === id)?.data.step.name;
  const into = edges.filter((edge) => edge.target === node.id);
  const possible = nodes
    .filter((other) => other.id !== node.id && !blocked.has(other.id))
    .flatMap((other) => {
      const { step } = other.data;
      return (EXITS[step.kind] ?? [null]).map((exit) => ({ source: other.id, exit, step }));
    })
    .filter(({ source, exit }) => !into.some((edge) => edge.source === source && edge.sourceHandle === exit));
  const label = (step, exit) => (exit ? `${step}: ${exit}` : step);
  return (
    <fieldset className="rows">
      <legend>Runs after</legend>
      {into.length === 0 && <p className="hint">Nothing: it starts right away.</p>}
      {into.map((edge) => (
        <div key={edge.id} className="row">
          <span>{label(name(edge.source), edge.sourceHandle)}</span>
          <button
            type="button"
            aria-label={`Not after ${label(name(edge.source), edge.sourceHandle)}`}
            onClick={() => onDisconnect(edge.id)}
          >
            ✕
          </button>
        </div>
      ))}
      {possible.length > 0 && (
        <select
          aria-label="Add a step that it runs after"
          value=""
          onChange={(event) => {
            const { source, exit } = possible[Number(event.target.value)];
            onConnect(source, exit, node.id);
          }}
        >
          <option value="">Add…</option>
          {possible.map(({ source, exit, step }, n) => (
            <option key={`${source}.${exit}`} value={n}>
              {label(step.name, exit)}
            </option>
          ))}
        </select>
      )}
      {into.length > 1 && (
        <p className="hint">It waits for all of them, and runs if at least one of these ways was taken.</p>
      )}
    </fieldset>
  );
}

export function StepForm({
  node,
  nodes,
  runAs,
  options,
  data,
  problems,
  onChange,
  onRename,
  onRemove,
  onInputs,
  ...graph
}) {
  const { step } = node.data;
  const { label, fields } = KINDS[step.kind];
  const problem = (name) =>
    problems
      .filter(({ field }) => field === name || field?.startsWith(`${name}.`))
      .map(({ message }) => message)
      .join("; ");
  const checkName = (name) => {
    if (!/^[A-Za-z_][A-Za-z0-9_]{0,62}$/.test(name)) return "Use letters, digits and _";
    return nodes.some((other) => other.id !== node.id && other.data.step.name === name)
      ? "Another step has this name"
      : null;
  };
  const known = new Set(["name", "needs", "when", "run_as", ...fields.map((field) => field.name)]);
  const others = problems.filter(({ field }) => !known.has(field?.split(".")[0]));
  return (
    <div className="form">
      <header>
        <h2>{label}</h2>
        <button type="button" onClick={onRemove}>
          Delete step
        </button>
      </header>
      {others.map(({ message }) => (
        <p key={message} className="bad">
          {message}
        </p>
      ))}
      <Field label="Name" problem={problem("name")} hint={`Later steps get its result as .steps.${step.name}`}>
        {(id) => <Committed id={id} value={step.name} check={checkName} onCommit={onRename} />}
      </Field>
      {fields
        .filter((field) => step[field.name] !== undefined || (field.show?.(step) ?? true))
        .map((field) =>
          field.type === "graphql" ? (
            <Query key={field.name} {...{ step, field, options, onChange, onInputs }} problem={problem(field.name)} />
          ) : (
            <StepField key={field.name} {...{ field, step, options, data, onChange }} problem={problem(field.name)} />
          ),
        )}
      <StepField
        field={{
          name: "when",
          label: "Only when",
          type: "jq",
          placeholder: ".payload.notify",
          hint: "Skips this step, and goes on after it, when this is false or null.",
        }}
        {...{ step, options, data, onChange }}
        problem={problem("when")}
      />
      {(WITH_RIGHTS.includes(step.kind) || step.run_as) && (
        <Field
          label="Has the rights of"
          problem={problem("run_as")}
          hint="The user is the one whose request led to the run. Without one, the step fails."
        >
          {(id) => (
            <Select
              id={id}
              value={step.run_as ?? ""}
              options={[
                ["", `As the workflow (${runAs === "user" ? "the user" : "the system"})`],
                ["user", "The user"],
                ["system", "The system"],
              ]}
              onChange={(run_as) => onChange(set(step, "run_as", run_as || undefined))}
            />
          )}
        </Field>
      )}
      <RunsAfter node={node} nodes={nodes} {...graph} />
      {problem("needs") && <p className="bad">{problem("needs")}</p>}
    </div>
  );
}

const INPUT_TYPES = [
  ["string", "Text"],
  ["number", "Number"],
  ["boolean", "Yes or no"],
  ["json", "Any JSON"],
];

/** The table whose changes start the workflow: those that the database has. */
function ChangeFields({ change, tables, problem, onChange }) {
  const table = change && findTable(tables, change.table);
  const operations = change?.operations ?? OPERATIONS.map(([name]) => name);
  const toggle = (list, name, on) => (on ? [...list, name] : list.filter((other) => other !== name));
  const setOperations = (operations) => {
    const next = { ...change, operations };
    if (!operations.includes("update")) delete next.columns;
    onChange(next);
  };
  return (
    <>
      <Switch
        label="Runs when rows of a table change"
        value={change !== undefined}
        onChange={(on) =>
          onChange(on ? { table: tables[0] ? tableName(tables[0]) : "", operations: ["insert"] } : undefined)
        }
      />
      {problem("on_change") && <p className="bad">{problem("on_change")}</p>}
      {change && (
        <>
          <Field label="Table" problem={problem("on_change.table")} hint={table?.comment}>
            {(id) => (
              <Select
                id={id}
                value={table ? tableName(table) : change.table}
                missing="not in the database"
                options={tables.map(tableName)}
                onChange={(name) => onChange({ table: name, operations })}
              />
            )}
          </Field>
          <fieldset className="checks">
            <legend>When</legend>
            {OPERATIONS.map(([name, label]) => (
              <Switch
                key={name}
                label={label}
                value={operations.includes(name)}
                onChange={(on) => setOperations(toggle(operations, name, on))}
              />
            ))}
            {problem("on_change.operations") && <p className="bad">{problem("on_change.operations")}</p>}
          </fieldset>
          {table && (
            <fieldset className="checks columns">
              <legend>Columns</legend>
              <p className="hint">
                Steps get the row as .payload.new and .payload.old, and who changed it as .payload.context
                {operations.includes("update") && ". Tick columns to only run when one of them is changed."}
              </p>
              {table.columns.map(({ name, type, key, values }) => (
                <div key={name} className="column">
                  {operations.includes("update") ? (
                    <Switch
                      label={name}
                      value={change.columns?.includes(name)}
                      onChange={(on) => {
                        const columns = toggle(change.columns ?? [], name, on);
                        onChange(set({ ...change, operations }, "columns", columns.length > 0 ? columns : undefined));
                      }}
                    />
                  ) : (
                    <span>{name}</span>
                  )}
                  <code title={values?.join(", ")}>
                    {type}
                    {key && " (key)"}
                  </code>
                </div>
              ))}
              {problem("on_change.columns") && <p className="bad">{problem("on_change.columns")}</p>}
            </fieldset>
          )}
        </>
      )}
    </>
  );
}

export function WorkflowForm({ meta, options, problems, onChange }) {
  const problem = (name) =>
    problems
      .filter(({ step, field }) => !step && field === name)
      .map(({ message }) => message)
      .join("; ");
  const change = (name, value) => onChange(set(meta, name, value));
  const inputs = meta.inputs ?? [];
  const { schedule } = meta;
  const [payload, setPayload] = useState(() => JSON.stringify(schedule?.payload ?? {}));
  const valid = readValue("json", payload) !== undefined;
  return (
    <div className="form">
      <h2>Workflow</h2>
      <Field label="Description">
        {(id) => (
          <Text id={id} value={meta.description} spellCheck={true} onChange={(text) => change("description", text)} />
        )}
      </Field>
      <Field
        label="Queue"
        problem={problem("queue")}
        hint="Decides how many runs go on at once, and how often they are tried."
      >
        {(id) => (
          <Select
            id={id}
            value={meta.queue}
            options={options.queues}
            onChange={(queue) => onChange({ ...meta, queue })}
          />
        )}
      </Field>

      <ChangeFields
        change={meta.on_change}
        tables={options.tables ?? []}
        problem={problem}
        onChange={(on_change) => {
          const next = set(meta, "on_change", on_change);
          // A run gets the change instead
          if (on_change) delete next.inputs;
          onChange(next);
        }}
      />

      {!meta.on_change && (
        <fieldset className="rows inputs">
          <legend>Inputs</legend>
          <p className="hint">What a run is started with. Steps get them as .payload.name</p>
          {problem("inputs") && <p className="bad">{problem("inputs")}</p>}
          {inputs.map((input, n) => {
            const update = (changes) =>
              change(
                "inputs",
                inputs.map((other, at) => (at === n ? { ...other, ...changes } : other)),
              );
            return (
              // biome-ignore lint/suspicious/noArrayIndexKey: the names change while they are typed
              <div key={n} className="input-row">
                <Text value={input.name} aria-label="Name" placeholder="Name" onChange={(name) => update({ name })} />
                <Select
                  value={input.type}
                  options={INPUT_TYPES}
                  onChange={(type) => update({ type, default: undefined })}
                />
                <button
                  type="button"
                  aria-label={`Remove ${input.name}`}
                  onClick={() => {
                    const left = inputs.filter((_, at) => at !== n);
                    change("inputs", left.length > 0 ? left : undefined);
                  }}
                >
                  ✕
                </button>
                <Default key={input.type} input={input} onChange={(value) => update({ default: value })} />
                <Switch label="Required" value={input.required} onChange={(required) => update({ required })} />
              </div>
            );
          })}
          <button
            type="button"
            onClick={() => change("inputs", [...inputs, { name: "", type: "string", required: false }])}
          >
            Add an input
          </button>
        </fieldset>
      )}

      <Switch
        label="Runs by itself, on a schedule"
        value={schedule !== undefined}
        onChange={(on) => {
          setPayload("{}");
          const { timeZone } = Intl.DateTimeFormat().resolvedOptions();
          change("schedule", on ? { cron: "0 6 * * *", timezone: timeZone ?? "UTC", payload: {} } : undefined);
        }}
      />
      {schedule && (
        <>
          <Field
            label="Cron"
            problem={problem("schedule.cron")}
            hint="Minute, hour, day of the month, month, day of the week."
          >
            {(id) => (
              <Text id={id} value={schedule.cron} onChange={(cron) => change("schedule", { ...schedule, cron })} />
            )}
          </Field>
          <Field label="Time zone" problem={problem("schedule.timezone")}>
            {(id) => (
              <Text
                id={id}
                value={schedule.timezone}
                onChange={(timezone) => change("schedule", { ...schedule, timezone })}
              />
            )}
          </Field>
          <Field
            label="Inputs of these runs (JSON)"
            problem={valid ? problem("schedule.payload") : "This is not JSON yet."}
          >
            {(id) => (
              <Text
                id={id}
                value={payload}
                onChange={(text) => {
                  setPayload(text);
                  const value = readValue("json", text);
                  if (value !== undefined) change("schedule", { ...schedule, payload: value });
                }}
              />
            )}
          </Field>
          <Field label="After a time without workers">
            {(id) => (
              <Select
                id={id}
                value={schedule.catch_up}
                options={[
                  ["latest", "Run the latest one that was missed"],
                  ["none", "Skip what was missed"],
                ]}
                onChange={(catch_up) => change("schedule", { ...schedule, catch_up })}
              />
            )}
          </Field>
        </>
      )}
      <Switch
        label="Steps have the rights of the user whose request led to the run"
        value={meta.run_as === "user"}
        onChange={(on) => onChange(set(meta, "run_as", on ? "user" : undefined))}
      />
      <Switch
        label="Keep the results of the steps when a run succeeds"
        value={meta.keep_outputs ?? true}
        onChange={(keep_outputs) => onChange({ ...meta, keep_outputs })}
      />
    </div>
  );
}

function Default({ input, onChange }) {
  const [text, setText] = useState(() => writeValue(input.default));
  if (input.type === "boolean") {
    return (
      <Select
        value={writeValue(input.default)}
        options={[
          ["", "No default"],
          ["true", "Yes by default"],
          ["false", "No by default"],
        ]}
        onChange={(value) => onChange(readValue("boolean", value))}
      />
    );
  }
  return (
    <Text
      value={text}
      type={input.type === "number" ? "number" : "text"}
      step="any"
      aria-label="Default"
      placeholder="No default"
      onChange={(text) => {
        setText(text);
        onChange(readValue(input.type, text));
      }}
    />
  );
}
