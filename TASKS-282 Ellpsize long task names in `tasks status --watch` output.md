# TASKS-282: Ellpsize long task names in `tasks status --watch` output

Status: active

## Description

In non-watch mode, there's no problem with long titles wrapping.

But in watch mode, it will look cleaner if we ellipsize titles that would cause wrapping (based on live detection of terminal width).
