import Protocol
set_option warningAsError true
open Lean Spelter

def answer (line : String) : Except String Json := do
  let j ← Json.parse line
  if let .ok trace := j.getObjVal? "trace" then
    let (w, es) ← fromJson? (α := World × List Event) trace
    return toJson (checkTrace w es)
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
