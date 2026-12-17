import Spelter
open Spelter

theorem only_the_api_writes_notes :
    stack.principals.filter (stack.mayWrite · "Notes") = ["Api"] := by decide

theorem nobody_deletes_notes :
    ∀ p ∈ stack.principals, ¬ stack.mayDelete p "Notes" := by decide

theorem nobody_reads_old_versions :
    stack.holders .getObjectVersion (.objects "Notes") = [] := by decide

theorem the_write_token_reaches_only_the_api :
    stack.secretRoutes = [("NOTES_WRITE_TOKEN", "Api", "/given/token/wiring")] ∧
    stack.report.secretOutputs = [] := by decide

theorem only_the_api_reads_its_parameter :
    stack.holders .getParameter (.parameter "Api") = ["Api"] := by decide

theorem only_the_api_is_public : stack.public = ["Api"] := by decide
