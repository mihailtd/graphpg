// What each kind of step is called, and the fields of its form.

const connection = (section, label) => ({
  name: "connection",
  label,
  type: "connection",
  section,
  hint: `Of worker.${section} in the configuration, which keeps the secrets.`,
});

/** The kinds of steps that reach something, for which it matters whose rights they have. */
export const WITH_RIGHTS = ["graphql", "http", "sql", "s3", "email", "enqueue"];

export const KINDS = {
  graphql: {
    label: "GraphQL",
    group: "Connect",
    start: { query: "" },
    fields: [
      { ...connection("graphql", "API"), name: "endpoint" },
      { name: "query", label: "Query or mutation", type: "graphql", required: true },
      {
        name: "variables",
        label: "Variables",
        type: "jq",
        placeholder: "{id: .payload.id}",
        hint: "An object with a value for each variable of the query.",
      },
    ],
  },
  http: {
    label: "HTTP request",
    group: "Connect",
    start: { method: "GET", url: "" },
    fields: [
      { ...connection("http", "Connection"), none: "None: the whole address is below" },
      { name: "method", label: "Method", type: "select", options: ["GET", "POST", "PUT", "PATCH", "DELETE"] },
      {
        name: "url",
        label: "Address",
        type: "text",
        placeholder: "https://api.example.com/orders/{id}",
        hint: "Below the address of the connection, if there is one. {id} is replaced by that parameter.",
        show: (step) => step.link === undefined,
      },
      {
        name: "link",
        label: "Address from a result",
        type: "jq",
        placeholder: ".steps.link.url",
        hint: "For links that an earlier step got. Instead of the address and the connection.",
      },
      {
        name: "params",
        label: "Parameters",
        type: "jq",
        placeholder: "{id: .payload.id, limit: 10}",
        hint: "An object. What the address does not use goes to the query string.",
      },
      { name: "body", label: "Body", type: "jq", placeholder: "{name: .payload.name}" },
      {
        name: "headers",
        label: "Headers",
        type: "headers",
        hint: "Everyone who can sign in can read them. Secrets belong to a connection.",
      },
      {
        name: "response",
        label: "The answer is",
        type: "select",
        options: [
          ["auto", "JSON or text"],
          ["text", "Text"],
          ["base64", "A file (base64, not stored)"],
        ],
      },
      { name: "timeout", label: "Timeout", type: "duration", placeholder: "30s" },
    ],
  },
  sql: {
    label: "SQL",
    group: "Connect",
    start: { statement: "", rows: true },
    fields: [
      { name: "statement", label: "Statement", type: "sql", required: true },
      { name: "params", label: "$1 (jsonb)", type: "jq", placeholder: "{id: .payload.id}" },
      { name: "rows", label: "The result is the rows, not their number", type: "switch" },
      { name: "role", label: "Role", type: "text", placeholder: "That of the worker" },
      { name: "statement_timeout", label: "Timeout", type: "duration", placeholder: "None" },
    ],
  },
  s3: {
    label: "S3 file",
    group: "Connect",
    start: { operation: "get", key: "" },
    fields: [
      connection("s3", "Bucket"),
      {
        name: "operation",
        label: "What to do",
        type: "select",
        options: [
          ["get", "Read a file"],
          ["put", "Store a file"],
          ["list", "List files"],
          ["export", "Store the rows of a query"],
          ["import", "Load the rows of a file"],
          ["presign", "Make a link to download a file"],
          ["presign_put", "Make a link to upload a file"],
          ["delete", "Delete a file"],
        ],
      },
      {
        name: "key",
        label: "Key",
        type: "jq",
        required: true,
        placeholder: '"invoices/" + .payload.id + ".pdf"',
        hint: "Of the file, or how the keys to list begin.",
      },
      { name: "content", label: "Content", type: "jq", show: (step) => step.operation === "put" },
      {
        name: "as",
        label: "The content is",
        type: "select",
        options: [
          ["auto", "JSON or text"],
          ["text", "Text"],
          ["base64", "Bytes (base64, not stored)"],
        ],
        show: (step) => ["get", "put"].includes(step.operation),
      },
      {
        name: "content_type",
        label: "Content type",
        type: "text",
        placeholder: "application/json",
        show: (step) => ["put", "export"].includes(step.operation),
      },
      {
        name: "query",
        label: "Query",
        type: "sql",
        required: true,
        show: (step) => step.operation === "export",
      },
      {
        name: "table",
        label: "Table",
        type: "text",
        placeholder: "public.orders",
        hint: "The columns of the file go to those with the same names.",
        show: (step) => step.operation === "import" && step.statement === undefined,
      },
      {
        name: "statement",
        label: "Or a statement",
        type: "sql",
        hint: "Instead of a table. $1 is a list of up to 1,000 rows (jsonb), and it runs for each such list.",
        show: (step) => step.operation === "import" && step.table === undefined,
      },
      {
        name: "params",
        label: "Parameters (jsonb)",
        type: "jq",
        placeholder: "{id: .payload.id}",
        hint: "$1 of the query, or $2 of the statement.",
        show: (step) => step.query !== undefined || step.statement !== undefined,
      },
      {
        name: "format",
        label: "Format",
        type: "select",
        options: [
          ["", "By the end of the key"],
          ["csv", "CSV"],
          ["jsonl", "JSON lines"],
          ["parquet", "Parquet"],
        ],
        show: (step) => ["export", "import"].includes(step.operation),
      },
      {
        name: "expires",
        label: "The link works for",
        type: "duration",
        placeholder: "15m",
        show: (step) => ["presign", "presign_put"].includes(step.operation),
      },
    ],
  },
  rust: {
    label: "Rust function",
    group: "Connect",
    start: { function: "" },
    fields: [
      {
        name: "function",
        label: "Function",
        type: "text",
        required: true,
        hint: "Of your own worker program, which gives it this name.",
      },
      { name: "input", label: "Input", type: "jq", placeholder: ".payload" },
    ],
  },
  email: {
    label: "Email",
    group: "Connect",
    start: { to: "", subject: "", text: "" },
    fields: [
      connection("smtp", "Mail server"),
      {
        name: "to",
        label: "To",
        type: "jq",
        required: true,
        placeholder: ".payload.email",
        hint: "An address, or a list of them.",
      },
      { name: "cc", label: "Cc", type: "jq" },
      { name: "reply_to", label: "Reply to", type: "jq" },
      { name: "subject", label: "Subject", type: "template", required: true, placeholder: "Order {{ payload.id }}" },
      { name: "text", label: "Text", type: "template", placeholder: "Hello {{ payload.name }}," },
      { name: "html", label: "HTML", type: "template", hint: "Values are escaped." },
      {
        name: "attachments",
        label: "Attachments",
        type: "jq",
        placeholder: '[{name: "a.pdf", content: .steps.file.content, base64: true}]',
      },
    ],
  },
  parse: {
    label: "Parse text",
    group: "Data",
    start: { from: ".payload.text", format: { type: "json" } },
    fields: [
      { name: "from", label: "Text", type: "jq", required: true },
      { name: "format", label: "Format", type: "format" },
    ],
  },
  map: {
    label: "Map data",
    group: "Data",
    start: { expression: "" },
    fields: [
      {
        name: "expression",
        label: "Result",
        type: "jq",
        required: true,
        placeholder: "{\n  name: .payload.name,\n  lines: [.steps.order.lines[] | .sku]\n}",
      },
    ],
  },
  if: {
    label: "If",
    group: "Flow",
    start: { condition: "" },
    fields: [
      {
        name: "condition",
        label: "Condition",
        type: "jq",
        required: true,
        placeholder: ".payload.total > 100",
        hint: "Goes on by yes, or by no when it is false or null.",
      },
    ],
  },
  delay: {
    label: "Delay",
    group: "Flow",
    start: { for: "5m" },
    fields: [
      { name: "for", label: "For", type: "duration", placeholder: "30s, 5m, 36h or 7d" },
      {
        name: "until",
        label: "Or until",
        type: "jq",
        placeholder: ".payload.remind_at",
        hint: "A date and time as text. The worker is free for other jobs meanwhile.",
      },
    ],
  },
  wait: {
    label: "Wait for a signal",
    group: "Flow",
    start: { signal: "", timeout: "7d" },
    fields: [
      {
        name: "signal",
        label: "Name of the signal",
        type: "jq",
        required: true,
        placeholder: '"approved:" + .payload.id',
        hint: "An application sends it by SQL or HTTP, such as after an approval.",
      },
      { name: "timeout", label: "At most", type: "duration", placeholder: "7d" },
    ],
  },
  enqueue: {
    label: "Add jobs",
    group: "Flow",
    start: { target: "", payloads: "" },
    fields: [
      { name: "target", label: "Workflow or target", type: "target" },
      {
        name: "payloads",
        label: "Payloads",
        type: "jq",
        required: true,
        placeholder: "[.steps.list.objects[] | {key}]",
        hint: "A list adds one job for each of its values: that is how to do something for each.",
      },
    ],
  },
};

export const kindLabel = (kind) => KINDS[kind]?.label ?? kind;

/** What a step works on, in a few words. */
export function summary(step) {
  switch (step.kind) {
    case "graphql":
      return step.query?.match(/\b(?:query|mutation)\s+(\w+)/)?.[1] ?? step.query?.match(/{\s*(\w+)/)?.[1];
    case "http":
      return `${step.method ?? "POST"} ${step.link ?? step.url ?? ""}`;
    case "sql":
      return step.statement?.trim().split(/\s+/).slice(0, 4).join(" ");
    case "s3":
      return `${step.operation} ${step.key}`;
    case "rust":
      return step.function;
    case "email":
      return step.subject;
    case "parse":
      return step.format?.type;
    case "if":
      return step.condition;
    case "delay":
      return step.for ?? step.until;
    case "wait":
      return step.signal;
    case "enqueue":
      return step.target;
    default:
      return step.expression?.trim().split("\n")[0];
  }
}
