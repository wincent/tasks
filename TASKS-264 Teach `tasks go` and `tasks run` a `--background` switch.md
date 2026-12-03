# TASKS-264: Teach `tasks go` and `tasks run` a `--background` switch

Status: open

## Description

These should detach from the controlling terminal and allow `tasks` to proceed in the background. Users can then monitor what's going on with `tasks status --watch` or `tasks tail`.

This is an alternative to simply running `tasks run N &` (which does background the tasks, but still surfaces their output in the terminal).
