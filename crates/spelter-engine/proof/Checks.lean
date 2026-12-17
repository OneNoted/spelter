import Approval

open Spelter
set_option warningAsError true

#print axioms exactAuthorization
#print axioms exactCompletion
#print axioms noReplay
#print axioms resumedAuthorization
#print axioms authorized
#print axioms composition
#print axioms noPermissionExpansion
#print axioms exactCoverage
#print axioms exactPolicy
#print axioms authorizedSecret
#print axioms authorizedBinding

namespace Tests

def create : Effect :=
  ⟨"links", "test", "Api", "Deployment", "create", false, some "west",
   1, some "cluster", "api", "g1", "inputs", "access", false⟩
def cleanup : Effect := { create with action := "delete", generation := "g0" }
def review (es : List Effect) : Authorization := ⟨"sha", "sha", [create,cleanup], es⟩

#guard resumes (review [cleanup]) [create]
#guard resumes (review []) [create, cleanup]
#guard !(resumes (review [create]) [create])
#guard !(resumes (review []) [cleanup, cleanup])
#guard !(resumes (review [create]) [{cleanup with target := "other"}])
#guard finishes (review [cleanup, create])
#guard finishes { review [] with approved := [] }
#guard !(finishes (review [create]))
#guard !(finishes (review [create, create, cleanup]))
#guard accepts (review [])
#guard accepts (review [cleanup, create])
#guard accepts (review [create])
#guard !(accepts (review [cleanup, cleanup]))
#guard !(accepts {review [] with claimed := "other"})
#guard !(accepts {review [] with approved := [create, create]})
#guard !(accepts {review [] with approved := [{create with action := "read"}]})
#guard !(accepts (review [{create with configuration := none}]))
#guard !(accepts (review [{create with generation := "g2"}]))
#guard !(accepts (review [{create with inputs := "changed"}]))
#guard !(accepts (review [{create with permissions := "broader"}]))
#guard !(accepts (review [{create with target := "other"}]))
#guard !(accepts (review [{create with destination := some "east"}]))
#guard !(accepts (review [{cleanup with deleteFirst := true}]))

def subject : Subject := ⟨"App", "Pod", false, false, none, some 1, some "test", some "api", some "{}"⟩
def access : Access := ⟨subject, [⟨"documents", "read"⟩], [⟨"EDITOR", "/token"⟩], []⟩
def allow (a : Access) : Policy := ⟨"spelter.permissions.v1", "links", "dev", true, [a], [], []⟩
def compare (a : Access) : Comparison := ⟨allow access, allow a⟩

#guard permits (compare access)
#guard permits (compare {access with bindings := [], secrets := []})
#guard !(permits (compare {access with bindings := [⟨"documents", "write"⟩]}))
#guard !(permits (compare {access with secrets := [⟨"EDITOR", "/other"⟩]}))
#guard !(permits (compare {access with imports := [⟨"other", "/token"⟩]}))
#guard !(permits (compare {access with subject := {subject with lookup := true}}))
#guard !(permits (compare {access with subject := {subject with additional := none}}))

end Tests
