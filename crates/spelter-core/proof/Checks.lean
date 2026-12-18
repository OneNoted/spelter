import Recovery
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

-- Pin the additional reports here. The workspace runner expects exactly
-- the original set of messages on stdout.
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
