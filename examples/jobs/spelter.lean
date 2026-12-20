import Spelter
open Spelter

theorem only_the_publisher_sends_jobs :
    stack.principals.filter (stack.mayWrite · "Jobs") = ["Publish"] := by decide

theorem only_the_consumer_receives_jobs :
    stack.holders .receiveMessage (.resource "Jobs") = ["Consume"] := by decide

theorem delivery_connects_jobs_to_the_consumer :
    stack.holders .deliver (.delivery "Jobs" "Consume") = ["ConsumeSubscription"] := by decide

theorem only_the_consumer_deletes_jobs :
    stack.principals.filter (stack.mayDelete · "Jobs") = ["Consume"] := by decide

theorem only_the_submitter_invokes_the_publisher :
    stack.holders .invokeFunction (.resource "Publish") = ["Submit"] := by decide

theorem no_named_secrets :
    stack.secretRoutes = [] ∧ stack.report.secretOutputs = [] := by decide

theorem no_public_urls : stack.public = [] := by decide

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
