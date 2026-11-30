# TASKS-128: Teach `tasks go` to accept the `--prompt` switch

Status: merged

## Description

For consistency with `tasks run` and `tasks pi`, and because it's useful; ie. if I do:

```
tasks go 'Task title here' --prompt 'Minor clarification here'
```

I get a brief, descriptive filename/title for the task, but have the opportunity to add additional context in a way that doesn't create clutter in the title.
