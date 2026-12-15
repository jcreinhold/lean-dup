import Lake
open Lake DSL

package lean_dup_worker where
  version := v!"0.2.0"

-- The development worker uses the semantic-search 0.13.0 source for Lean 4.37.0.
-- The packaged installer replaces this Git require with a local path to the
-- Lean payload from the Rust semantic runtime crate.
require «lean-semantic-search» from git
  "https://github.com/jcreinhold/lean-semantic-search.git" @ "ede57e99ef9a7a3992cec605ea8fe99f3299506b" / "lean"

@[default_target]
lean_lib LeanDup where
  roots := #[`LeanDup]
  globs := #[.andSubmodules `LeanDup]

-- The native worker executable: Rust spawns this under `lake env` in the
-- audited workspace and speaks JSONL (see `LeanDup.Server`). The retired
-- capability dylib + lean-rs worker pool transport is gone.
lean_exe «lean-dup-worker» where
  root := `Main
  -- `importModules` loads compiled module extensions through the interpreter.
  supportInterpreter := true
