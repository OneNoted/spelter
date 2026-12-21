import Recovery
import Fence
set_option warningAsError true

#print axioms Spelter.wellFormed
#print axioms Spelter.noOrphan
#print axioms Spelter.releaseOnly
#print axioms Spelter.releasedSurvives
#print axioms Spelter.retainedSurvives
#print axioms Spelter.retiredExit
#print axioms Spelter.protectedCurrent
#print axioms Spelter.acceptedPath
#print axioms Spelter.recoveryConverges
#print axioms Spelter.recreationNeedsPermission
#print axioms Spelter.availability
#print axioms Spelter.editedRetries
#print axioms Spelter.initialSound
#print axioms Spelter.noDestruction
#print axioms Spelter.traceSound
#print axioms Spelter.protectedRow
#print axioms Spelter.splitPath
#print axioms Spelter.Fence.soundStep
#print axioms Spelter.Fence.noLostUpdate
#print axioms Spelter.Fence.keepsUpdates
#print axioms Spelter.Fence.freshSound
#print axioms Spelter.claimedSurvives
#print axioms Spelter.occupantNeedsAdoption
#print axioms Spelter.replacedNeverDeleted

/-- info: 'Spelter.stepPolicy' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms Spelter.stepPolicy
/-- info: 'Spelter.deleteOrDestroy' does not depend on any axioms -/
#guard_msgs in
#print axioms Spelter.deleteOrDestroy
/-- info: 'Spelter.ownership' does not depend on any axioms -/
#guard_msgs in
#print axioms Spelter.ownership
/-- info: 'Spelter.managedExit' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms Spelter.managedExit
