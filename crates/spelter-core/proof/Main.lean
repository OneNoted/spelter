import Protocol
set_option warningAsError true
open Lean Spelter

def answer (line : String) : Except String Json := do
  let j ← Json.parse line
  if let .ok traces := j.getObjVal? "traces" then
    let runs ← fromJson? (α := List (World × List Event)) traces
    return toJson (!runs.isEmpty && runs.all fun (w, es) => checkTrace w es)
  let (r, t) ← fromJson? (α := Option Row × Transition) j
  return toJson (step r t)

def main : IO Unit := do
  let input ← IO.getStdin
  let output ← IO.getStdout
  repeat
    let line ← input.getLine
    if line.isEmpty then break
    match answer line with
    | .error msg => throw (IO.userError msg)
    | .ok j => output.putStrLn j.compress
