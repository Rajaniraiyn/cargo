# Fewer jobs at once while memory is low

On Windows and Linux, no further compiler is started while less than about 768 MB of memory is
available. One can always run, so the build still finishes.

- Turn off: `fork.watch-memory = false`
- Code: `src/compiler/job_queue/memory.rs`
