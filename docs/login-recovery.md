# Recovery trial for guided sign-in

On 2026-12-25, the Mac ran a local experiment with Provable 5031ab0b.
The important regression case is a new borrower finishing while an old
command can still act. Simulator deletion alone cannot prove exclusive use.

## Scope

The trial used a disposable HOME for Provable's service registry, a
separate records directory and the usual shared cache for the named
`xcodebuild` lock. Only the trial's service commands and test used the
Mac's normal CoreSimulator environment. The two servers were local processes
under the same user with separate scratch state. Neither the host check nor
the simulator constituted a security boundary. No real subscription was used.

The test adapted `borrows.<trial> = "stopped"` for a temporary resource.
The service was healthy when a simulator with the trial's unique name was
absent. Stop created it. Start deleted its exact UDID and checked absence.
Both commands used the same file lock. A query failure or multiple matches
was an error. The test required exactly one matching simulator and could
never create a replacement. These inverted operations were experimental.
The regular `ios-logins` check has no such service dependency.

## Observations

Times below are UTC. Each interruption targeted only the trial coordinator
and, where specified, its matching direct keeper child.

| Case | Observation |
| --- | --- |
| Baseline | The command passed and the simulator was removed. |
| Kill during acquisition | At 19:21:02.589 the coordinator died while the create helper was paused. Creation finished at 05.791. The keeper waited on the helper lock, released at 06.271 and verified absence at 06.380. This depended on the helper lock. |
| Kill keeper and coordinator | At 19:21:10.776 both died during a six-second probe. A new borrower settled the open transaction at 13.662 and ran at 14.333. It removed its new simulator at 14.615. The old probe wrote another marker at 16.643. |
| Kill during real XCTest | After XCTest reported starting, the coordinator died at 19:22:13.551. The keeper recorded the transaction as undone at 17.719. At 19:22:23 the old shell and both fixtures were still present. By 19:22:41 the process group was empty. |
| Persistent deletion failure | Both the original release and keeper retry failed. A passing probe produced `service_not_returned`. A failing probe retained `check_failed`. Both recorded `output.borrows.not_returned`. Clearing the fault and explicitly returning the service restored absence in each case. |

The six-second probe demonstrated overlap, not interference with a new
simulator. It wrote a timestamp after waking. A regression test can reproduce
this without Xcode by holding the old command behind a barrier, killing the
coordinator and keeper, then attempting to borrow again. Require evidence
that the old command can no longer write before the second command starts.
If the previous holder cannot be stopped or fenced off, keep the resource
unavailable. Separately verify resource restoration and preserve any original
test failure. Recovery must also run when a test pass can be reused.

## Local protection and regression test

Both guided login entry points take an advisory lock on
`$HOME/.cache/nix3code/ios-logins.lock` before creating resources.
The test shell holds the descriptor through its cleanup trap, independently
of the Provable coordinator. The file stays in place between runs so that
every contender opens the same inode. A busy lock returns 75.

Run `provable shell -- scripts/test-login-recovery` on macOS. It creates
a temporary project and home, verifies a contender is refused with status 75
while the holder is active, kills only the coordinator it started, and then
checks the lock invariant: a contender may never enter while the old holder is
still alive or running its exit trap (returning 75 until release when the
holder survives, or succeeding immediately only once guarded Provable has
stopped the old holder and closed its descriptor). It needs no simulator.

This only serializes cooperating tests sharing that home. It cannot stop
other Xcode jobs, ensure cleanup after a hard kill, or establish that every
descendant has stopped when the last descriptor closes. The broader service
recovery case above still needs a Provable-level test.
