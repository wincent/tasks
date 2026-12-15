# TASKS-487: Allow README.md at the root of the task store

Status: active

## Description

GitHub visitors can select the task-history branch without knowing what it is. Allow a regular file named exactly `README.md` at the root so the branch can explain what it contains and link back to the project. Today the task-history branch is always named `tasks`; the exception should apply to the root of the task store being scanned, not to a literal branch or checkout name. Making the branch name configurable is out of scope (see [TASKS-488](TASKS-488%20Make%20the%20task-history%20branch%20name%20configurable%20per%20user.md) for supporting configurability via user-level config).

- Skip the root README during ticket scans, regardless of its contents, both in the live task checkout and when scanning the committed tree without a checkout. It must not be listed, validated, numbered, or archived as a ticket.
- Keep existing validation for other unexpected entries. Do not extend the exception to README files inside archive buckets or to a symlink or directory named `README.md`.
- Add regression coverage for both scan modes: `tasks check` and `tasks list` succeed with a root README present and still diagnose unrelated unexpected entries.
