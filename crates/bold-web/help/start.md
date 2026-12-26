# Getting started with the BoldOS dashboard

The dashboard runs on this Mac at `http://127.0.0.1:8480/`. It listens on the loopback addresses only.

## The first sign-in

- At install, BoldOS writes a one-time link to `/Library/Application Support/BoldOS/dashboard/first-claim.url`. It works once and expires after 24 hours.
- At any time, run `boldos dashboard link` in Terminal. It prints a new link that works once and expires after 15 minutes.
- Open the link in a browser on this Mac. The token is in the part after `#`, so the browser does not send it in a request line.

## Later sign-ins

- Type the approval passphrase on the sign-in screen. It is not your macOS password.
- Or run `boldos dashboard link` again.

The session lives in the page's memory only. BoldOS sets no cookie. A reload or a closed tab ends it.

## The setup wizard

A new Mac opens on this page.

1. In Terminal, run `sudo boldos approval passphrase set`. BoldOS asks for this passphrase before it changes the Mac.
2. Choose the profile (`server` or `shared`), the FileVault choice (`on`, `off` or `keep`) and a name.
3. Read the plan. It lists each check, the value now, and the value after.
4. Apply it. Setup changes macOS settings, so it asks for the approval passphrase.

## The home page

The home page shows the verified state: each check with the value it wants and the value it got. A red check stands first, under "Needs attention". Nothing is shown as healthy unless a check observed it.
