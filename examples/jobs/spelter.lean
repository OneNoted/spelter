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
