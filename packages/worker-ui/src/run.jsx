import { useEffect, useId, useRef, useState } from "react";
import { post } from "./api.js";
import { href } from "./router.js";
import { readValue, writeValue } from "./values.js";

/** `inputs`: what the workflow asks for. `example`: a payload to begin with, when it asks for none. */
export function RunButton({ name, inputs = [], example = {} }) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" className="primary" onClick={() => setOpen(true)}>
        Run
      </button>
      {open && <RunDialog name={name} inputs={inputs} example={example} onClose={() => setOpen(false)} />}
    </>
  );
}

function Input({ input, value, onChange }) {
  const id = useId();
  const label = `${input.name}${input.required ? "" : " (optional)"}`;
  if (input.type === "boolean") {
    return (
      <label className="switch">
        <input
          type="checkbox"
          checked={value === "true"}
          onChange={(event) => onChange(String(event.target.checked))}
        />
        {input.name}
      </label>
    );
  }
  const field = {
    value,
    required: input.required,
    spellCheck: false,
    onChange: (event) => onChange(event.target.value),
  };
  return (
    <div className="form-field">
      <label htmlFor={id}>{label}</label>
      {input.type === "json" ? (
        <textarea id={id} rows={4} placeholder="JSON" {...field} />
      ) : (
        <input id={id} type={input.type === "number" ? "number" : "text"} step="any" {...field} />
      )}
      {input.description && <p className="hint">{input.description}</p>}
    </div>
  );
}

/** The payload that the fields make. Throws for JSON that is none. */
function payloadOf(inputs, values) {
  const payload = {};
  for (const { name, type } of inputs) {
    const value = readValue(type, values[name]);
    if (value === undefined && values[name] !== "") throw new Error(`${name} is not JSON.`);
    if (value !== undefined) payload[name] = value;
  }
  return payload;
}

function RunDialog({ name, inputs, example, onClose }) {
  const dialog = useRef(null);
  const heading = useId();
  const [text, setText] = useState(() => JSON.stringify(example, null, 2));
  const [values, setValues] = useState(() =>
    Object.fromEntries(
      inputs.map((input) => [input.name, writeValue(input.default ?? (input.type === "boolean" ? false : undefined))]),
    ),
  );
  const [state, setState] = useState({ busy: false, error: null });
  useEffect(() => dialog.current.showModal(), []);

  const submit = async (event) => {
    event.preventDefault();
    let payload;
    try {
      payload = inputs.length > 0 ? payloadOf(inputs, values) : JSON.parse(text);
    } catch (error) {
      setState({ busy: false, error: inputs.length > 0 ? error.message : `The payload is not JSON: ${error.message}` });
      return;
    }
    setState({ busy: true, error: null });
    try {
      const { id } = await post("workflows", name, "run", { payload });
      window.location.hash = href(`jobs/${encodeURIComponent(id)}`);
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
        {inputs.map((input) => (
          <Input
            key={input.name}
            input={input}
            value={values[input.name]}
            onChange={(value) => setValues({ ...values, [input.name]: value })}
          />
        ))}
        {inputs.length === 0 && (
          <label>
            Payload (JSON)
            <textarea rows={8} spellCheck={false} value={text} onChange={(event) => setText(event.target.value)} />
          </label>
        )}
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
