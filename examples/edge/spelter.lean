import Spelter
open Spelter

theorem only_the_gateway_is_public : stack.public = ["Gateway"] := by decide

theorem only_the_api_and_its_watcher_hold_history :
    stack.binders (.d1 "History") = ["Api", "Watch"] := by decide

theorem only_watch_sees_what_the_api_does : stack.watchers "Api" = ["Watch"] := by decide

theorem only_the_api_holds_the_rest :
    [Target.kv "Notes", .kv "Receipts", .r2 "Archive", .queue "Changes", .durable "Api" "Visits"].all
      (stack.binders · == ["Api"]) := by decide

theorem only_the_gateway_calls_the_api : stack.binders (.service "Api") = ["Gateway"] := by decide

theorem only_the_gateway_reads_notes_through_the_notebook :
    stack.binders (.calls "Api" "Notebook") = ["Api", "Gateway"] := by decide

theorem nothing_else_reaches_the_api : stack.callers "Api" = ["Api", "Gateway"] := by decide

theorem the_gateway_binds_the_api_its_notebook_and_its_workflow_only :
    stack.bindsExactly "Gateway" [.service "Api", .calls "Api" "Notebook", .workflow "Api" "Publish"] := by
  decide

theorem only_the_api_consumes_changes : stack.consumers "Changes" = ["Api"] := by decide

theorem only_the_api_runs_on_a_schedule : stack.scheduled = ["Api"] := by decide

theorem the_write_token_reaches_only_the_api :
    stack.readersOfSecret "EDGE_WRITE_TOKEN" = some ["Api"] := by decide
