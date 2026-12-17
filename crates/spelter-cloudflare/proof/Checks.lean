import Worker

open Spelter
set_option warningAsError true

#print axioms exactBindings
#print axioms confinedWrites
#print axioms unchangedDomain
#print axioms noSideEffects
#print axioms updateAuthorized
#print axioms unchangedIsReadOnly
#print axioms uploadMatchesPlan

namespace Tests

def handler : Contract := ⟨"sharing::Sharing", [⟨"SHOW_COUNTS", "bool"⟩]⟩
def release : Release := ⟨handler, handler, ["SHOW_COUNTS"], []⟩
def target : Target := ⟨"our-account", "sharing", "example.org"⟩
def worker : Change :=
  ⟨"Site", "Cloudflare.WorkerScript", some target.worker, "update",
    false, false, 0, 0, false, 0, ["bundle", "vars", "assets"]⟩
def domain : Change :=
  ⟨"Apex", "Cloudflare.CustomDomain", some target.domain, "noop",
    false, false, 0, 0, false, 0, []⟩
def review (changes : List Change) : Review := ⟨target, release, ⟨target.stack, "prod", changes⟩, "pinned"⟩

#guard decidePlan (review [worker, domain]) == .update
#guard decidePlan (review [domain, worker]) == .update
#guard decidePlan (review [{worker with action := "noop"}, domain]) == .unchanged

def stale : Contract := {handler with fields := [⟨"SHOW_COUNTS", "String"⟩]}
def extra : Contract := {handler with fields := handler.fields ++ handler.fields}
def privileged : Contract := {handler with fields := [⟨"DB", "D1"⟩]}

#guard !acceptsRelease {release with required := stale}
#guard !acceptsRelease {release with variables := []}
#guard !acceptsRelease {release with variables := ["SHOW_COUNTS", "EXTRA"]}
#guard !acceptsRelease {release with resources := ["DB"]}
#guard !acceptsRelease ⟨extra, extra, ["SHOW_COUNTS", "SHOW_COUNTS"], []⟩
#guard !acceptsRelease ⟨privileged, privileged, ["DB"], []⟩
#guard !acceptsRelease {release with required := {handler with handler := "other::Worker"}}

def denied (cs : List Change) := decidePlan (review cs) == .deny
#guard denied []
#guard denied [worker]
#guard denied [worker, domain, domain]
#guard denied [worker, worker]
#guard denied [domain, domain]
#guard denied [worker, {domain with action := "update"}]
#guard denied [worker, {domain with target := some "different.example.org"}]
#guard denied [worker, {domain with leftovers := 1}]
#guard denied [worker, {domain with lifecycle := true}]
#guard denied [worker, {domain with removals := 1}]
#guard denied [{worker with lifecycle := true, action := "noop"}, domain]
#guard denied [{worker with removals := 1}, domain]
#guard denied [worker, {domain with grants := 1}]
#guard denied [{worker with target := none}, domain]
#guard denied [{worker with target := some "/accounts/other/workers/scripts/sharing"}, domain]
#guard denied [{worker with properties := ["resources"]}, domain]
#guard denied [{worker with properties := ["unknown"]}, domain]
#guard denied [{worker with conditional := true}, domain]
#guard denied [{worker with renamed := true}, domain]
#guard denied [{worker with grants := 1}, domain]
#guard denied [{worker with leftovers := 1, action := "noop"}, domain]
#guard ["create", "delete", "replace", "adopt", "read", "forget", "run", "unknown"].all
    (fun action => denied [{worker with action := action}, domain])
#guard decidePlan ⟨target, release, ⟨"sharing", "dev", [worker, domain]⟩, "pinned"⟩ == .deny
#guard decidePlan ⟨target, release, ⟨"other", "prod", [worker, domain]⟩, "pinned"⟩ == .deny

def upload : Upload :=
  ⟨review [worker, domain], target.worker, "pinned", ["SHOW_COUNTS"], [], true, false, false⟩

#guard canUpload upload
#guard !canUpload {upload with review := review [{worker with action := "noop"}, domain]}
#guard !canUpload {upload with target := "/accounts/other/workers/scripts/sharing"}
#guard !canUpload {upload with digest := "changed"}
#guard !canUpload {upload with variables := []}
#guard !canUpload {upload with variables := ["SHOW_COUNTS", "OTHER"]}
#guard !canUpload {upload with resources := ["DB"]}
#guard !canUpload {upload with activeVersion := false}
#guard !canUpload {upload with workersDev := true}
#guard !canUpload {upload with previewUrls := true}

end Tests
