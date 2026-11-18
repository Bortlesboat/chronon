---
name: chronon-query-profile
description: Analyze Chronon profiles with chronon-query without loading raw profiles or SQLite into context. Use this for bounded LLM profile analysis, hotspot attribution, and temporal checks that require command-backed evidence.
allowed-tools: 'Bash(chronon-query:*)'
---

# Chronon query profile analysis

Use `chronon-query` as the only interface to the profile. Do not inspect raw
profile files, SQLite directly, source code, logs, or shell-filtered output
unless the user explicitly asks.

## Rules

- Start each command that reads a profile with `--budget 8000`.
- Use only direct commands that start with `chronon-query`.
- Do not use pipes, redirects, `jq`, `grep`, `sed`, `awk`, `sqlite3`, Python, or
  shell chaining during profile analysis.
- Use returned handles like `f38` and `s12` in follow-up commands.
- Use `--thread` and `--process` after `summary` identifies the relevant stream.
- Keep limits small: `top --limit 10`, `callers --limit 10`,
  `stacks --limit 1` or `2`, `timeline --bucket 1s --limit 6`,
  `windows --top 3 --limit 5`, `diff --limit 10`.
- If `budget_exceeded` is `true`, reduce `--limit` or `--top` when the command supports those options.
- If a row limit of one still exceeds the budget, report the limit instead of an unsupported diagnosis.
- `summary` has no row-limit option. For an over-budget summary, retry once with `--budget 16000`.
  If that retry also exceeds its budget, report the limit and stop the analysis.
- If `truncated` is `true`, describe the result as a limited preview.
- Check `frames_truncated` in each `stacks` row. Do not present omitted frames as observed evidence.

## Command forms

```bash
chronon-query summary --budget 8000 <profile>
chronon-query top --budget 8000 <profile> --process <pid> --thread <tid> --sort self-time --limit 10
chronon-query callers --budget 8000 <profile> --process <pid> --thread <tid> --frame f<ID> --limit 10
chronon-query stacks --budget 8000 <profile> --process <pid> --thread <tid> --contains f<ID> --limit 1
chronon-query stacks --budget 8000 <profile> --stack s<ID> --limit 1
chronon-query timeline --budget 8000 <profile> --process <pid> --thread <tid> --bucket 1s --limit 6
chronon-query windows --budget 8000 <profile> --process <pid> --thread <tid> --bucket 1s --top 3 --limit 5
chronon-query diff --budget 8000 <profile> --process <pid> --thread <tid> --a STARTus..ENDus --b STARTus..ENDus --limit 10
```

Run `chronon-query manifest` only if the command surface is unknown or a command
fails due to syntax.

## Default workflow

For a root-cause profile analysis:

1. Run `summary`.
2. Pick the main thread from `summary.threads`.
3. Run `top --sort self-time` for that thread.
4. For the hottest actionable leaf frames, run `callers`.
5. Run `stacks --contains f<ID>` for the same frames to inspect a root-to-leaf preview.
   Use `stacks --stack s<ID>` to resolve a returned stack handle.
6. Use `timeline` only when the profile has phases, multiple modes, or unclear
   timing.
7. Use `diff` only for explicit before/after ranges or phase regressions.

`callers` and `stacks` are the strongest follow-up commands after `summary`.
`callers` identifies callers of a hot frame. `stacks` supplies call-path evidence.
`top` ranks candidates. `timeline` checks phase behavior.
`diff` and `windows` are useful for temporal-regression tasks, but they are
usually unnecessary for a single root-cause profile.

## Interpreting output

- `top.percent` is relative to `total_samples_in_scope`.
- `callers.percent_of_scope` is relative to all samples in scope.
- `callers.percent_of_target` is relative to samples with the target
  frame.
- `diff.a_percent` and `diff.b_percent` are cumulative frame percentages within
  each range and scope.
- Stack frames are root-to-leaf. The final frame is the self-time leaf.

- A stack handle identifies the complete captured stack, but its response can omit middle frames.
  Previews include up to 12 root frames and 12 leaf frames.
  `--contains` can also include the selected frame between those ends.
  `--stack` uses the same preview limit. Check `frames_truncated` before a claim about a complete call path.

- If two threads have the same sample count over the same interval, global
  percentages are often half of thread-local percentages. State the basis.

## Findings

For each major claim, include the process and thread IDs, frame ID, function name, sample
count, percentage and basis, exact command evidence, and confidence.

Good finding:

> On thread 2564007, `process_vm_readv` (`f38`) has 435 self samples, 5.79% of
> `total_samples_in_scope = 7510`. `callers` shows 415/435 samples come through
> `LinuxProcess::read`, so scalar remote reads dominate this syscall cost.

Weak finding:

> Chronon is slow in syscalls.

## Final answer

If the user asks for JSON, return valid JSON with no markdown fences and no
prose outside the object. Include:

```json
{
  "verdict": "...",
  "root_cause": "...",
  "evidence": ["..."],
  "commands_run_exact": ["..."],
  "confidence": "...",
  "suggested_fix": "..."
}
```

Keep `commands_run_exact` honest. Include every `chronon-query` command used.
If the user did not ask for JSON, write concise prose with command-backed facts.
