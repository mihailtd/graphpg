// Values of inputs, as the fields of forms show them.

/** A text as the value that `type` asks for; `undefined` if it is none. */
export function readValue(type, text) {
  if (text === "") return undefined;
  if (type === "string") return text;
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

export const writeValue = (value) =>
  value === undefined || value === null ? "" : typeof value === "string" ? value : JSON.stringify(value);
