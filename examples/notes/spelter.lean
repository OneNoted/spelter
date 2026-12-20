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

theorem each_function_writes_only_its_own_log_group :
    ∀ p ∈ stack.principals, ∀ group,
      (∀ a ∈ [Action.createLogStream, .putLogEvents],
        stack.mayDo p a (.logGroup group) → group = p ++ "Logs") ∧
      ¬ stack.mayDo p .createLogGroup (.logGroup group) := by
  intro p hp group
  have writes := List.all_eq_true.mp (by decide : stack.principals.all fun p =>
    [Action.createLogStream, .putLogEvents].all (stack.confined p · (some (p ++ "Logs")))) p hp
  have creates := List.all_eq_true.mp (by decide : stack.principals.all fun p =>
    stack.confined p .createLogGroup none) p hp
  refine ⟨fun a ha may => ?_, fun may => ?_⟩
  · exact (Option.some.inj (confinedLogs (List.all_eq_true.mp writes a ha) may)).symm
  · exact absurd (confinedLogs creates may) (by simp)
