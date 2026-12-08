# Nullability

Whether a field is `T` or `T!` decides whether every client checks it for `null`. graphpg makes a value non-null when the database guarantees it, and lets you declare it where PostgreSQL has no way to: a composite type's attributes, a view's columns, a function's result. This page lists how each value is typed, and how to declare the rest with `@notNull`.

## Where nullability comes from

| Value | Non-null when | Otherwise |
| :--- | :--- | :--- |
| Table column | `NOT NULL`, or its type is a `NOT NULL` domain | nullable |
| Array column's elements | `@notNull` on the column | nullable (`[String]`): a PostgreSQL array may hold `NULL` |
| Key column (`id`, `databaseId`, a key's own fields) | always, for a table's primary key; for a view, when the key is [declared](views.md#keys) or a simple view's base table's primary key | a materialized view's key from a unique index stays nullable |
| View or materialized view column | `@notNull` on the column, or a key column as above | nullable: PostgreSQL records no `NOT NULL` for views |
| Composite type attribute | `@notNull` on the attribute, or its type is a `NOT NULL` domain | nullable: PostgreSQL has no `NOT NULL` for attributes |
| Function returning one row or value | `@notNull` on the function | nullable: a function may return `NULL` |
| Function returning a set | the list always (`[T]!`); its elements when they are rows, or with `@notNull` | value elements nullable (`[Int]!`) |
| Function argument | without a default (`a: Int!`) | with a default: optional |
| Connections, edges, `pageInfo`, `totalCount` | always | — |

## `@notNull`

A line of its own in the object's comment, like the other [comment hints](configuration.md#comment-hints), versioned with the migration that creates the object. The rest of the comment is still the description.

```sql
CREATE DOMAIN amount AS numeric NOT NULL CHECK (VALUE >= 0);

CREATE TYPE invoice_line AS (title text, quantity numeric);
COMMENT ON COLUMN invoice_line.title IS E'What was sold.\n@notNull';

CREATE TYPE invoice_total AS (id uuid, total amount, lines invoice_line[], memo text);
COMMENT ON COLUMN invoice_total.lines IS '@notNull';

CREATE FUNCTION save_invoice(n int, line invoice_line) RETURNS invoice_total LANGUAGE sql VOLATILE AS $$ ... $$;
COMMENT ON FUNCTION save_invoice(int, invoice_line) IS '@notNull';

CREATE VIEW invoice_items AS
  SELECT i.id AS invoice_id, li.*
  FROM invoices i, JSON_TABLE(i.payload, '$.lineItem[*]'
    COLUMNS (sequence int PATH '$.sequence', title text PATH '$.title', note text PATH '$.note')) li;
COMMENT ON VIEW invoice_items IS '@primaryKey invoice_id, sequence';
COMMENT ON COLUMN invoice_items.title IS '@notNull';
```

```graphql
type InvoiceLine {
  """What was sold."""
  title: String!
  quantity: Decimal
}
input InvoiceLineInput { title: String!, quantity: Decimal }

type InvoiceTotal {
  id: UUID
  total: Decimal!          # a NOT NULL domain, no hint needed
  lines: [InvoiceLine!]!   # @notNull on an array: the array and its elements
  memo: String
}
input InvoiceTotalInput { id: UUID, total: Decimal!, lines: [InvoiceLineInput!]!, memo: String }

type InvoiceItem {
  invoiceId: UUID!         # a declared key
  sequence: Int!
  title: String!           # @notNull
  note: String
}

type Mutation {
  saveInvoice(n: Int!, line: InvoiceLineInput!): InvoiceTotal!
}
```

What the hint does on each object:

- **A composite type's attribute** (`COMMENT ON COLUMN <type>.<attribute>`): non-null in the object type, and required in the `<Type>Input` type, so a client must send it. `@name` names an attribute too.
- **A view's or materialized view's column**: non-null in the view's type, and required in its create input when it has no default. Key columns are never required on create, since the base table usually fills them.
- **A function**: the result is non-null (`InvoiceTotal!`), and each element of a set or an array it returns (`orderNumbers: [Int!]!`, `orderTags: [String!]!`). On a function of a row (a computed column), the field is non-null.
- **An array** (a column, an attribute or a function's result): the array and its elements. There is no hint for elements alone.
- **A table column**: non-null, as for a view's column. Prefer `NOT NULL`, which PostgreSQL enforces.

The tag is case-sensitive, alone on its line: `@notnull` or `@notNullable` are left in the description. `graphpg.yaml` wins over hints elsewhere, but has no setting for nullability: the hint lives with the DDL it describes. In watch mode, adding or removing a hint (or `ALTER DOMAIN ... SET NOT NULL`) reloads the schema.

## What is checked

**Writes are.** A required input field is checked when the request arrives (a `400`), before anything reaches the database, whether it is written in the query or sent in variables (graphpg checks variables against their declared types, as the GraphQL spec's variable coercion requires):

```json
{ "query": "mutation($line: InvoiceLineInput!) { saveInvoice(n: 1, line: $line) { id } }",
  "variables": { "line": { "quantity": "2" } } }
```

```json
{ "errors": [{ "message": "Missing value for non-null input object field InvoiceLineInput.title",
               "extensions": { "code": "BAD_USER_INPUT" } }] }
```

This matters most for composite attributes: PostgreSQL rejects a `NULL` in a `NOT NULL` column itself, but nothing rejects one in an attribute.

**Reads are not.** `@notNull` is a promise about your data that graphpg does not verify when it reads: a value that is `NULL` anyway is returned as `null` in a non-null field, and a client generated from the schema may not expect it. Declare it only where the database guarantees it: a value computed with `coalesce`, a column of an inner join, a value a function always sets. A column from the outer side of a join can be `NULL`, and so can a `JSON_TABLE` column whose path is missing from a document.

## In OpenAPI

The OpenAPI document follows the same rules. A nullable column is `["<type>", "null"]` and a non-null one is not; create bodies list non-null columns without a default as `required` (a view's key columns excepted, as in GraphQL); a composite type's schema lists its `@notNull` attributes and `NOT NULL` domain attributes as `required`.

## In generated TypeScript

[GraphQL Code Generator](type-safety.md#graphql-graphql-code-generator) and [openapi-typescript](type-safety.md#rest-openapi-typescript-and-openapi-fetch) read these types, so a non-null field is a `string`, not a `string | null`, in the code the client compiles against:

```ts
const { saveInvoice } = await client.request(SaveInvoice, { n: 1, line: { title: "Pen" } });
saveInvoice.total;                         // string (Decimal), no null check
saveInvoice.lines.map((l) => l.title);     // InvoiceLine[], each title a string
```

Adding `@notNull` to a value changes the exported SDL and OpenAPI document: re-export them (`graphpg schema export`), as for any migration. For clients it is a compatible change on output (a value that was `T | null` is `T`) and a breaking one on input (a field they could leave out is required), so release it as such.
