# Security

Please report a security problem privately, not in a public issue.

Use GitHub's private vulnerability reporting: open the
[Security tab](https://github.com/vzsoares/nanduti/security) of this repository
and choose **Report a vulnerability**.

Say which commit you used, your system, and the steps that show the problem.
This is maintained on a best-effort basis. Fixes go to `main`; older commits do
not get patches.

## What to keep in mind

nanduti runs agents and shell commands with your user's rights. Anyone who can
write to `NANDUTI_HOME` or reach its tmux server can act as you. `export` may
contain secrets.
