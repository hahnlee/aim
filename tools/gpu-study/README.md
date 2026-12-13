# Persistent Metal renderer

Standard boots use the renderer with eligible [native forks](../../docs/fork.md#android-zygote-study). Guest-init owns the daemon and its private socket.
The standalone comparison exercises both direct ANGLE and the daemon.

Run the [comparison](testing.md#reproduce) from the checkout root, one guest
at a time. Both backends use the same guest executable, EGL loader and
vendor thunks. The daemon forwards work over a private Unix socket to a
long-lived ANGLE process.

- [Settings and renderer coverage](testing.md#settings-through-the-daemon)
- [Window buffers and native fences](testing.md#window-buffers-and-native-fences)
- [Performance decision and measurements](measurements.md)

## Independent sessions after native fork

The native control holds a red pbuffer current on a second thread while
the main thread launches children in alternating order. A Darwin fork child
closes the parent's two renderer descriptors. A spawned child drops them
on exec. Each opens its own SESSION and passes a worker socket, checks
that it has no current display, compiles a unique shader and verifies all
64 × 64 green pixels. The parent checks its red pixel between children
and after the last exit. Only the renderer loads Metal.

Across three runs, excluding the first pair of each, median launch through
wait was 9.240 ms for fork and 10.239 ms for spawn. Fork won all 30 pairs.
The parent renderer thread parks during launch. The fork child uses stack
storage and descriptor operations. Neither runs ART or the guest syscall
layer in this control. See [the fork constraints](../../docs/fork.md).
