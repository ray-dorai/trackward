# OMP → Trackward

OMP and pi expose the same compatibility-critical extension lifecycle. This
adapter loads Trackward's shared pi-family implementation with an OMP identity.
It records prompts, pre-execution tool calls, results, assistant messages, and
the final session file through the local spool.

## Install

```sh
mkdir -p ~/.omp/agent/extensions
ln -s /PATH/TO/trackward/examples/omp/trackward-omp.ts \
  ~/.omp/agent/extensions/trackward.ts
```

The adapter defaults the agent identity to `omp`. Optionally set an explicit
actor in the environment used to launch OMP:

```sh
export TRACKWARD_ACTOR=omp@your-name
```

Project-local discovery uses `.omp/extensions/`. Capture does not contact the
network; `trackward serve` or `trackward harvest` drains the spool separately.

## Test

```sh
examples/omp/run-tests.sh
```

The contract test samples session start/resume, prompt capture, pre-execution
tool ordering, result correlation, model response, session artifact pinning,
and offline trail verification.
