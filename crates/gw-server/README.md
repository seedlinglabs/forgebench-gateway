# gw-server

The native gateway: routes, access, checks and dispatch. [dist/RUN.md](dist/RUN.md) says how to run it.

`./system.sh all [COMMIT]` builds a commit and runs the gates for money and access under failure on it: restarts, a frozen or lost store, a full disk, a provider that breaks off, faults put into the code, Python to native and back, and a long mix. `./system.sh parts` lists the parts. Each takes less than ten minutes once the volume has its compiled dependencies, runs alone with `./system.sh PART`, and can run beside the others. Results are in `$OUT/summary.txt`, with the hash of the build.
