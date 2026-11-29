# ADR-0004: Use a shared query language for tasks

## Status

Accepted and implemented (v0.2.0).

## Context

As a project accumulates tickets, archiving them one by one becomes tedious. A selector for tickets that are merged and haven't been updated in more than 30 days would help with bulk archiving. The same selector could be useful for listing or searching tasks, so a query language specific to `archive` would create an unnecessary second way to filter tickets.

## Decision

Use one query language to select tasks for listing, search, and bulk actions such as archiving. An expression like `status:merged AND updated > 30 days` illustrates the desired selection, not a commitment to that syntax. Define whether a time predicate compares a timestamp or an elapsed age before choosing the notation. `updated` should reflect the last change to the ticket record, not a move into or out of the archive. A query filters the command's candidate set; it does not implicitly expand it to include archived tickets.

Bulk mutations should first preview the matching ticket IDs and require an explicit apply step. Applying a preview must not silently act on tickets that weren't shown. Read-only queries don't need an apply step.

### Adopted syntax and semantics

- Pass queries via `-q` / `--query EXPR` on `tasks list`, `tasks search`, and `tasks archive`. Visibility remains command-scoped: `tasks list` and `tasks search` require `--include-archived` to widen their candidate set, and `tasks archive --query` operates only on unarchived tickets.
- Support typed predicates `status:<value>` (recorded ticket status), `title:<substring>` (case-insensitive substring), and `updated:<expr>`, combined with `NOT`, `AND`, `OR` (in that precedence order) and parentheses.
- Define `updated:` as comparing the UTC timestamp of the last committed edit to the ticket record (ignoring archive and unarchive moves), rather than an elapsed age:
  - Calendar periods (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, `today`, `yesterday`) match the entire UTC period; `<` and `>=` compare against the period start, while `<=` and `>` compare against its end.
  - Relative expressions (`N minutes|hours|days|weeks|months ago` or dot-separated `30.days.ago`, with 30-day months) compare against the exact cutoff instant when paired with a comparator (`<`, `<=`, `>`, `>=`), or match the cutoff's UTC day, hour, or minute bucket when no comparator is given.
- Resolve `updated:` history lazily and in batches only for tasks whose query evaluation actually reaches an `updated:` predicate.
- For `tasks archive --query`, print the previewed tickets in list format, require interactive terminal confirmation before mutating anything (printing only the preview when non-interactive), and revalidate the previewed set under task and metadata locks in a single commit without adding newly matching tickets.

## Consequences

Users can check which tickets a query matches before using it for a bulk action. Command-specific visibility rules still apply, so sharing a query language does not make archived tickets visible by default.
