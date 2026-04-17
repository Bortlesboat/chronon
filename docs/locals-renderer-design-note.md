# Locals Renderer Design Note

What this PR is trying to do is make `chronon dump --locals` actually useful in real debugging conditions, not just in toy examples. The objective is to show local values from live processes and core files without executing target code. We do not get values from unwind, we get pointers. So the real problem is: take raw `PyObject*` pointers from remote memory and produce readable output safely, even when memory is partial, stale, recursive, or huge.

The data path starts with frame locals extraction. For each non-synthetic Python frame, we read local names from `localsplusnames` on the code object and read slot pointers from `localsplus` on the frame. That gives us `name -> pointer` bindings and preserves argument vs local classification by slot index. At that stage we still have no rendered values, only addresses.

The core design choice is splitting rendering into two phases: planning and formatting. This is deliberate, and it is the center of the implementation.

In the planning phase, we walk from a root pointer and build a bounded object graph. Nodes are object addresses with summaries. Edges represent container relationships (item edges or dict key/value edges). This phase enforces hard quotas for depth, node count, edge count, per-container fanout, and total char budget. If we hit limits or remote reads fail, we mark truncation and stop expanding that branch.

In the formatting phase, we turn that planned graph into Python-like text. Because structure is already decided, formatting is deterministic: no surprise expansion decisions in the middle of string building, no repeated structural pointer-chasing, and consistent truncation (`...`) and recursion markers (`<recursion>`).

Why not gather and render in one recursive pass? Because one-pass recursion mixes structural exploration with string assembly, and that creates unstable behavior under budget pressure and bad memory. One early deep branch can eat the entire budget and starve siblings. Mid-render read failures leave awkward partial-state logic. Shared/cyclic graphs push you into ad-hoc memoization inside the formatter anyway. You end up with output that is order-sensitive, harder to reason about, and harder to keep bounded.

Why BFS-style planning instead of DFS-style planning? For this use case, we want useful summaries under tight budgets. BFS preserves top-level signal across siblings and gives a better “shape first” view of containers. DFS tends to tunnel into the first branch and can spend budget before you see peer items, which is usually worse for triage output.

The split also improves correctness and maintainability. Traversal logic and CPython layout handling stay isolated from presentation. We can test structural invariants separately from rendering style. We can change formatter policy later without touching pointer-chasing code. This matters because dict/set/unicode internals are version/layout-sensitive, and we want that complexity contained in traversal/read modules, not scattered through display code.

Safety-wise, the renderer assumes remote memory is hostile. Reads are bounded. Arithmetic is overflow-checked. Container scans skip invalid/deleted/tombstone entries. Unknown types degrade to stable pointer reprs instead of guessing. Failure mode is intentionally “bounded partial output,” not “try forever” and not “crash trying.”

So the right framing for this PR is: `--locals` is the user-facing feature, but the main technical asset is a bounded remote object graph renderer that converts raw CPython pointers into deterministic debug output under hard constraints.
