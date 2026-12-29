# Metrics

A metric is a number your business has a name for: *no-show rate*, *revenue*, *average stay*. Define it once, next to the table, and every API serves the same number: GraphQL, REST, and AI agents over MCP. Dashboards and agents stop writing their own version of it.

## Define a metric

In the table's SQL comment, one line each, versioned with your migrations:

```sql
COMMENT ON TABLE appointments IS 'Appointments of a clinic.
@metric noShowRate: 100.0 * count(*) FILTER (WHERE status = ''no_show'') / nullif(count(*), 0) -- Share of missed appointments, in percent
@metric revenue: sum(fee) FILTER (WHERE status = ''done'') -- Fees of the appointments that took place
@metric averageStay: avg(ended_at - started_at)';
```

A line is `@metric <name>: <aggregate expression> -- <description>`. The description is optional, but write one: it is in the schema, where people and agents read what the number means and its unit.

Or in `graphpg.yaml`, which wins over a comment's metric of the same name:

```yaml
entities:
  appointments:
    metrics:
      noShowRate:
        sql: "100.0 * count(*) FILTER (WHERE status = 'no_show') / nullif(count(*), 0)"
        description: Share of missed appointments, in percent
```

The expression is any PostgreSQL expression that gives **one value for a set of rows**: `sum`, `count`, `avg`, `percentile_cont(...) WITHIN GROUP (...)`, your own aggregates, and arithmetic over them. It uses the columns of its own table. For a metric over several tables, make a [view](views.md) that joins them and put the metric on the view.

## Use it

A metric is an aggregate like `sum` or `avg`, so it takes the same filters and groupings:

```graphql
{
  appointmentsConnection(filter: { clinicId: { equalTo: 7 } }) {
    aggregates { metrics { noShowRate revenue } }
    byMonth: groupedAggregates(
      groupBy: [STARTS_AT_TRUNCATED_TO_MONTH]
      having: { metrics: { noShowRate: { greaterThan: 10 } } }
    ) {
      keys
      metrics { noShowRate }
    }
  }
}
```

```
GET /rest/appointments/aggregate?metrics=noShowRate,revenue&group=startsAt:month
→ [ { "keys": { "startsAt:month": "2026-01-01T00:00:00+00:00" }, "count": 120, "metrics": { "noShowRate": 8.3, "revenue": 5400 } }, … ]
```

- **Per related row.** Connections of a parent row have them too: `clinics { appointmentsConnection { aggregates { metrics { noShowRate } } } }`.
- **On search results.** [Searches](graphql-api.md#search-fields) that match rows have `aggregates` and `groupedAggregates` over every match.
- **AI agents.** `search_schema` finds a metric by its name and description, so an agent asked about missed appointments uses your definition.
- **Numbers are numbers** (`Float`), like `sum` and `avg`. Other types keep theirs: an `interval` is an `Interval`.

## Who sees what

A metric runs in the caller's request, as the caller's role. With Row-Level Security it covers **only the rows that caller may see**: the same `revenue` is one clinic's for its manager and everyone's for the owner. A role that may not read a column gets an error for metrics that use it.

A metric can use a column hidden with `omit: true`. Its value then reveals something about that column, most of all over few rows, so define such metrics with care.

## Checks

PostgreSQL checks each metric when graphpg reads the schema, by evaluating it for no rows:

| Problem | Example | Instead |
| :--- | :--- | :--- |
| Not one value for a set of rows | `fee * 2` | `sum(fee * 2)` |
| Fails without rows | `100 * count(*) / count(*)` | `100 * count(*) / nullif(count(*), 0)` |
| An unknown column | `sum(price)` | |
| More than an expression | `sum(fee); ...`, SQL comments, `$1`, backslashes in strings | |

A wrong metric in `graphpg.yaml` is a configuration error. A wrong one in a comment is left out, with a warning in the log.

PostgreSQL does not update comments: after renaming a column, update the metrics that use it in the same migration.

## Fast metrics

Metrics use whatever the database has. Ordinary tables are read by parallel workers; TimescaleDB's columnstore and ParadeDB's index answer groupings themselves ([analytics speed](performance.md#aggregates-on-columnar-storage)). For numbers over a long history that many people open, keep them in a materialized view or a continuous aggregate, and define the metric on that.
