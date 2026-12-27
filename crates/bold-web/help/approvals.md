# Approvals and the approval passphrase

Every BoldOS action has a tier.

- Tier 0 (observe) reads state.
- Tier 1 (reversible) changes state with a snapshot, a verify step and an automatic rollback.
- Tier 2 (disruptive) needs a human factor.

## A Tier 2 action in the dashboard

The dashboard asks for the approval passphrase each time. helperd checks it. The dashboard only forwards it and keeps no copy.

- Five wrong passphrases lock it for 15 minutes.
- To set it: `sudo boldos approval passphrase set` in Terminal.
- To reset it: `sudo boldos approval reset` in Terminal.

## Approve on a terminal

A Tier 2 call without the passphrase makes an approval that lives 10 minutes. Run the command it shows, for example `sudo boldos approval ok disk-clean-caches_0d72`. The id says what it is for. It shows the action and asks y or n. Then repeat the action. The terminal path is the stronger one: macOS checks your password or Touch ID.

## Apple's sign-in pop-up

"Apple sign-in" shows the pop-up "Your Apple Account is being used to sign in to a new device" when it is on this Mac's screen. Allow and Don't Allow each need the approval passphrase, typed for that one pop-up. No approval opens them, so an agent or a delegate cannot answer. After Allow the page shows the code once, for one minute. Never give the code to anyone who asks for it.

The passphrase never unlocks `approval.ok`, `approval.passphrase.set` or `approval.reset`.
