# LLM Support

Use an LLM agent to analyze Chronon binary profiles with `chronon-query`.
The tool returns JSON with limits on rows and output size.
The bundled `chronon-query-profile` skill teaches the agent to find hot frames,
inspect call paths, and support its conclusions with query results.

This guide covers installation, an example capture, and a first analysis request.
The later sections explain the commands that the agent uses.
You can also run those commands directly from a terminal.

!!! note "Experimental, source installation only"

    `chronon-query` is a separate executable. Python wheels, the
    `chronon-profiler` Cargo package, and prebuilt CLI archives do not include it.
    Commands and JSON fields can change between revisions.


## Install the query tool

You need a Rust toolchain, a C compiler, and the `chronon` CLI.
See [Installation](tutorial.md#installation) for the CLI.

Install the query tool from source:

```bash
git clone https://github.com/hudson-trading/chronon.git
cd chronon
cargo install --locked --path crates/chronon-query
chronon-query --help
```


## Install the agent skill

The source checkout contains the skill at
`crates/chronon-query/skills/chronon-query-profile/SKILL.md`.
The skill is a separate installation from the `chronon-query` executable.

From the Chronon checkout, copy the skill into your agent's personal skill directory:

=== "Codex"

    ```bash
    mkdir -p "$HOME/.agents/skills/chronon-query-profile"
    cp crates/chronon-query/skills/chronon-query-profile/SKILL.md \
      "$HOME/.agents/skills/chronon-query-profile/SKILL.md"
    ```

=== "Claude Code"

    ```bash
    mkdir -p "$HOME/.claude/skills/chronon-query-profile"
    cp crates/chronon-query/skills/chronon-query-profile/SKILL.md \
      "$HOME/.claude/skills/chronon-query-profile/SKILL.md"
    ```

These locations make the skill available across your local projects.
For a project-only installation, copy the same file into the project's skill directory:

| Agent | Path from the project root |
|-------|----------------------------|
| Codex | `.agents/skills/chronon-query-profile/SKILL.md` |
| Claude Code | `.claude/skills/chronon-query-profile/SKILL.md` |

Create the parent directory before you copy the file.
Copy the file again when you want to update the installed skill from a newer checkout.
See the [Codex skill locations](https://learn.chatgpt.com/docs/build-skills#where-codex-loads-local-skills)
and [Claude Code skill locations](https://code.claude.com/docs/en/skills#where-skills-live)
for discovery rules.

Start a new agent session after installation.
Make sure that `chronon-query --help` works in the agent's shell.
The agent needs access to both the executable and the profile file.


## Capture a profile

If you already have a binary profile, use it in the next section.
For a small example, save this program as `query_demo.py`:

```python
--8<-- "docs/guide/examples/query_demo.py"
```

The program runs arithmetic for three seconds, then hashes values for three seconds.
Capture both phases in one binary profile:

```bash
chronon run --mode all --format binary -o profile.bin -- python3 query_demo.py
```

The query tool accepts Chronon binary files with Python, native, or perf frames.
It also accepts merged profiles. The current reader requires format v5.
See [Binary format compatibility](how-to.md#binary-format-compatibility) for older files.


## Ask the agent to analyze the profile

Start your agent from the directory that contains `profile.bin`.
Select the skill explicitly in your request:

=== "Codex"

    ```text
    Use $chronon-query-profile to analyze profile.bin.
    Find the main hotspots and compare 1s..2s with 4s..5s.
    Include the sample counts, percentages, and commands that support each finding.
    ```

=== "Claude Code"

    ```text
    /chronon-query-profile Analyze profile.bin.
    Find the main hotspots and compare 1s..2s with 4s..5s.
    Include the sample counts, percentages, and commands that support each finding.
    ```

For your own capture, replace the filename and time ranges.
The skill starts with a summary, selects a relevant thread, and inspects hot frames and their callers.
It starts profile queries with `--budget 8000`.
For an over-budget summary, it retries once with `--budget 16000`.
If that retry also exceeds its budget, the agent reports the limit instead of a profile diagnosis.
The skill keeps raw profiles and SQLite indexes outside the conversation.

The example has arithmetic work in its first phase and hash work in its second phase.
An answer must connect those phases to the returned frame IDs, sample counts, and call paths.
The sections below explain how to inspect the same evidence yourself.


## Find hot frames and call paths

Start with a summary:

```bash
chronon-query summary profile.bin --pretty
```

The response includes sample counts, process and thread IDs, and hot frames.
The `next_actions` field suggests queries to try next.

Use `top` to compare self and cumulative sample counts:

```bash
chronon-query top profile.bin --sort self-time --limit 10 --pretty
chronon-query top profile.bin --sort cumulative --limit 10 --pretty
```

Self counts include a frame only when it is the leaf, or innermost frame.
Cumulative counts include a frame anywhere in the stack, once per sample.
A high self count points to work inside that frame.
A high cumulative count can instead come from functions that the frame calls.
These counts estimate where time goes. They do not measure function durations or invocation counts.

Each row includes a frame, its sample count, and its percentage of samples in the selected scope.
For example, part of a response can look like this:

```json
{
  "frame": {"id": "f123", "function": "hash_values"},
  "samples": 294,
  "percent": 49.0
}
```

This row attributes 49% of samples to `hash_values`.
In self-time output, those samples have `hash_values` as their leaf frame.
The sample count, percentage, and frame handle vary between captures.

Frame handles such as `f123` identify frames for subsequent queries.
Replace `f123` below with a frame handle from your own output.

For a frame handle from `top`, inspect its callers, callees, and stack previews:

```bash
chronon-query callers profile.bin --frame f123 --limit 10 --pretty
chronon-query callees profile.bin --frame f123 --limit 10 --pretty
chronon-query stacks profile.bin --contains f123 --limit 5 --pretty
```

Each returned stack handle identifies a complete captured stack.
The response shows a preview of that stack.
Replace `s456` with one of those handles to inspect a single call path:

```bash
chronon-query stacks profile.bin --stack s456 --limit 1 --pretty
```

Check each row's `frames_truncated` before you treat its frames as a complete call path.
The preview includes up to 12 root frames and 12 leaf frames.
With `--contains`, it also includes the selected frame if that frame lies between those ends.
`--stack` uses the same preview limit.

Query output lists stack frames from root to leaf.
The Python API instead iterates frames from leaf to root.
Handles refer to one profile's index. Do not reuse them for a different profile.


## Inspect changes over time

Find phases with a timeline and hot frames per window:

```bash
chronon-query timeline profile.bin --bucket 500ms --limit 20 --pretty
chronon-query windows profile.bin --bucket 1s --top 3 --limit 10 --pretty
```

The first phase shows stacks through `arithmetic`.
The second phase shows stacks through `hash_values`.
Profile time includes interpreter startup, so the transition varies between captures.

Restrict a query to a time range, or compare two ranges:

```bash
chronon-query top profile.bin --sort self-time --from 1s --to 2s --pretty
chronon-query diff profile.bin --a 1s..2s --b 4s..5s --limit 10 --pretty
```

Times are relative to profile start. Bare numbers mean microseconds.
Suffixes include `us`, `ms`, and `s`, with decimal values such as `1.5s`.
The Python API's `Sample.timestamp_us` instead uses the Unix epoch.
Ranges include their start and exclude their end.
`diff` compares cumulative frame counts and their percentage of samples in each range.

To select a thread, use its ID from the summary:

```bash
chronon-query top profile.bin --thread 12345 --from 1s --to 2s --pretty
```

For a merged profile, also select the process that owns the thread:

```bash
chronon-query top merged.bin --process 12000 --thread 12345 --pretty
```

`--thread` alone matches that thread ID across all processes.
In merged profiles, `--process` selects one process's thread.
The `--process` option requires `--thread`.


## Index files and SQL

The first query creates `profile.bin.chrononq/index.sqlite` next to the capture.
The profile directory must permit writes for index creation or replacement.
Subsequent queries reuse the index. A change in source size, source modification
time, or index schema causes a rebuild.

You can create or rebuild the index explicitly:

```bash
chronon-query index profile.bin
chronon-query index profile.bin --force
```

The index is derived data. You can remove the `.chrononq` directory and
recreate it from the original profile.

Use `sql` for a bounded, read-only `SELECT` or `WITH` query:

```bash
chronon-query sql profile.bin \
  'SELECT frame_id, function, file, line FROM frame ORDER BY frame_id' \
  --max-rows 10 --max-bytes 10000 --pretty
```

The `frame` table describes frames. `stack_frame` describes their order in stacks.
`sample_run` stores runs of repeated samples, with `sample_count` as their weight.
A row count from `sample_run` is therefore not a logical sample count.
Use the standard query commands for temporal analysis unless you need custom SQL.
The experimental schema can change.


## Commands and output limits

| Command | Purpose | Default row limit |
|---------|---------|-------------------|
| `index` | Create or rebuild the SQLite index | — |
| `manifest` | Describe commands and response fields, optionally for a profile | — |
| `summary` | Report profile metadata and initial hot frames | 20 thread streams, 8 frames per ranking |
| `top` | Rank self or cumulative frames | `20` |
| `callers`, `callees` | Inspect immediate frame relationships | `20` |
| `stacks` | Show stacks for a frame or stack handle | `10` |
| `timeline` | Count samples per bucket, default `100ms` | `200` |
| `windows` | Show hot frames per bucket, default `10s` and top `3` | `50` |
| `diff` | Compare cumulative frames across two time ranges | `20` |
| `sql` | Execute a read-only query | `50` |

Most commands accept `--limit`. `windows` also accepts `--top`.
The `sql` command instead uses `--max-rows` and `--max-bytes`.
Its default byte limit is `50000`.

The global `--budget` option limits the serialized JSON, with a default of
`200000` bytes and a minimum of `18`. `--pretty` produces indented JSON.
The final newline on stdout is outside this byte limit.
If a response exceeds the budget, the tool replaces it with a smaller error
response or a minimal `{"truncated":true}` response.

Check `truncated` before you interpret a result as complete.
Reduce a supported row limit or time range when the response exceeds its budget.
For `summary`, the skill uses the bounded retry described above because that command has no row-limit option.
An output limit does not limit the work required to build an index or execute SQL.

```bash
chronon-query top profile.bin --limit 5 --budget 10000
chronon-query manifest --pretty
```


## See also

- [Binary capture and replay](how-to.md#how-to-capture-binary-profiles-for-later-analysis)
- [Python API tutorial](../python-api/tutorial.md)
- [Binary format](../internals/binary-format.md)
