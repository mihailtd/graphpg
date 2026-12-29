// What the editor knows about the GraphQL APIs.
import {
  buildClientSchema,
  buildSchema,
  getNamedType,
  isLeafType,
  isObjectType,
  isRequiredArgument,
  Kind,
  parse,
} from "graphql";
import { useEffect, useState } from "react";
import { api } from "./api.js";

const schemas = new Map();

function load(endpoint, refresh) {
  if (refresh || !schemas.has(endpoint)) {
    const path = `editor/schema/${encodeURIComponent(endpoint)}${refresh ? "?refresh=true" : ""}`;
    const schema = api(path).then(({ sdl, introspection }) =>
      sdl ? buildSchema(sdl, { assumeValid: true }) : buildClientSchema(introspection, { assumeValid: true }),
    );
    schema.catch(() => schemas.delete(endpoint));
    schemas.set(endpoint, schema);
  }
  return schemas.get(endpoint);
}

/** The schema of a connection. */
export function useSchema(endpoint) {
  const [state, setState] = useState({});
  const [version, setVersion] = useState(0);
  useEffect(() => {
    if (!endpoint) return undefined;
    let current = true;
    load(endpoint, version > 0).then(
      (schema) => current && setState({ endpoint, schema }),
      (error) => current && setState({ endpoint, error: error.message }),
    );
    return () => {
      current = false;
    };
  }, [endpoint, version]);
  const { schema, error } = state.endpoint === endpoint ? state : {};
  return { schema, error, reload: () => setVersion((v) => v + 1) };
}

/** The fields of the queries and mutations: `[{operation, name, description}]`. */
export function operations(schema) {
  return [
    ["query", schema.getQueryType()],
    ["mutation", schema.getMutationType()],
  ].flatMap(([operation, type]) =>
    Object.values(type?.getFields() ?? {}).map(({ name, description }) => ({ operation, name, description })),
  );
}

const MAX_FIELDS = 12;

/** Fields to start with: the plain ones, or those of the nodes of a connection. */
function selection(type, indent, depth = 0) {
  const named = getNamedType(type);
  if (isLeafType(named)) return "";
  const pad = "  ".repeat(indent);
  if (!isObjectType(named)) return ` {\n${pad}  __typename\n${pad}}`;
  const fields = Object.values(named.getFields()).filter((field) => !field.args.some(isRequiredArgument));
  const nodes = fields.find((field) => field.name === "nodes");
  let lines;
  if (nodes && depth < 3) {
    lines = [`nodes${selection(nodes.type, indent + 1, depth + 1)}`];
  } else {
    lines = fields.filter((field) => isLeafType(getNamedType(field.type))).map((field) => field.name);
    // Such as the payload of a mutation, which has the row in a field
    if (lines.length === 0 && depth < 3) {
      const field = fields.find((field) => isObjectType(getNamedType(field.type)));
      lines = [field ? `${field.name}${selection(field.type, indent + 1, depth + 1)}` : "__typename"];
    }
  }
  const body = lines.slice(0, MAX_FIELDS).map((line) => `${pad}  ${line}\n`);
  return ` {\n${body.join("")}${pad}}`;
}

/** A query for a field, with what it requires as variables. */
export function writeOperation(schema, operation, name) {
  const type = operation === "query" ? schema.getQueryType() : schema.getMutationType();
  const field = type.getFields()[name];
  // Mutations are nothing without their arguments
  const args = field.args.filter(
    (arg) => isRequiredArgument(arg) || (operation === "mutation" && arg.name !== "first"),
  );
  const declared = args.map((arg) => `$${arg.name}: ${arg.type}`).join(", ");
  const passed = args.map((arg) => `${arg.name}: $${arg.name}`).join(", ");
  const title = name[0].toUpperCase() + name.slice(1);
  const call = `${name}${passed && `(${passed})`}${selection(field.type, 1)}`;
  return `${operation} ${title}${declared && `(${declared})`} {\n  ${call}\n}\n`;
}

const TYPES = { String: "string", ID: "string", Int: "number", Float: "number", Boolean: "boolean" };

/** The variables of a query as inputs of a workflow; `null` if it cannot be read. */
export function variablesOf(query) {
  let document;
  try {
    document = parse(query);
  } catch {
    return null;
  }
  const operation = document.definitions.find((definition) => definition.kind === Kind.OPERATION_DEFINITION);
  return (operation?.variableDefinitions ?? []).map(({ variable, type, defaultValue }) => {
    const required = type.kind === Kind.NON_NULL_TYPE;
    const inner = required ? type.type : type;
    return {
      name: variable.name.value,
      type: (inner.kind === Kind.NAMED_TYPE && TYPES[inner.name.value]) || "json",
      required: required && !defaultValue,
    };
  });
}
