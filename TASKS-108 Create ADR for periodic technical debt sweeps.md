# TASKS-108: Create ADR for periodic technical debt sweeps

Status: merged

## Description

Create an ADR describing a periodic process for reducing technical debt by performing a series of sweeps over the entire codebase.

We recently did such a sweep with the following prompt:

> Sweep through the codebase with subagents looking for:
>
> 1. Performance improvements.
> 2. Security concerns.
> 3. Other (non-performance, non-security) bugs.
> 4. Ways we could improve the test suite without increasing its cost (ie. removing duplicates, improving readability, identifying low-value or poorly architected tests etc).
>
> Instruct each subagent to put a summary of actionable findings into a task, which I will then review and can split into subtasks if warranted.

This produced tasks TASKS-81, TASKS-82, TASKS-83, and TASKS-84.

I followed up with:

> `tasks run` runs entire tasks at a time, so, I need you to split all the work into a series of smaller tasks that i can execute in priority order. This is an opportunity to remove any duplication between tasks.
>
> After doing this, close each of TASKS-{81,82,83,84} with a comment containing a list of the IDs and titles of the tasks that were split off from it.

Finally, after all the tasks were completed, I issued one final prompt in a new session to identify any follow-ups:

> See recent commits (from $rev1 up to the current `HEAD`) which were made in response to TASKS-85 through TASKS-107. These were tasks created as part of an audit looking for:
>
> - Performance improvements.
> - Security concerns.
> - Other (non-performance, non-security) bugs.
> - Test suite optimizations aimed at reducing cost, improving readability, while maintaining useful coverage and removing not-useful and duplicate coverage).
>
> Perform a final review sweep over the total diff to identify any follow-up actions that should be completed before finalizing this audit.

The goal of this task is to codify this process in a document that we can use on a periodic basis to guide future audits. The document itself can be evolved as we discover additional aspects that could benefit from this kind of sweep, and as we learn how to increase the efficacy of the existing instructions.
