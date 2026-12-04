# Sound: ALSA core and virtio-sound

Ferrite can play sound through QEMU's `virtio-sound-pci` device with Arch's alsa-utils, unmodified: `aplay -l`, `aplay -D hw:0,0`, `aplay -D plughw:0,0` with resampling, `aplay` on the default device (alsa-lib's dmix), and `speaker-test`. This covers Stage 1 and Stage 2 of [sound-usb-io-plan.md](sound-usb-io-plan.md). Intel HDA (Stage 3) is not written yet, but the driver interface was shaped so it can plug in.

## What user space sees

The kernel registers character major 116 and creates the nodes with Linux's static minor numbers. The card, PCM and /proc text uses Linux's strings, so the tools print the same output as on Linux.

| Node or file | What it is |
|---|---|
| `/dev/snd/controlC0` (116:0) | control device: card info, PCM enumeration, an empty mixer |
| `/dev/snd/pcmC0D0p` (116:16) | playback substream of PCM device 0 |
| `/dev/snd/pcmC0D0c` (116:24) | capture substream (built when the device reports one) |
| `/proc/asound/cards`, `pcm`, `devices`, `version` | card list and PCM list as Linux formats them |
| `/proc/asound/card0/pcm0p/sub0/{info,hw_params,sw_params,status}` | per-substream state, plus `card0/id` and the `SoundCard -> card0` symlink |

The card is `virtio-snd` / `VirtIO SoundCard` / `VirtIO SoundCard at pci/0000:00:03.0/virtio0`, and PCM 0 is `virtio-snd` / `VirtIO PCM 0`, exactly as Linux names them.

## Design

The code lives in `kernel/src/sound/` and is split by what Linux splits.

| File | Linux counterpart | Contents |
|---|---|---|
| `mod.rs` | `sound/core/init.c`, `sound.c` | card registry, chrdev dispatch, /dev nodes, /proc/asound, a sleeping mutex |
| `ctl.rs` | `control.c` and the PCM part of `pcm.c` | control ioctls |
| `params.rs` | `pcm_native.c` (refine, rules), `pcm_lib.c` (intervals, choose), `pcm_misc.c` (format table) | the hw_params configuration-space engine |
| `pcm.rs` | `pcm_native.c`, `pcm_lib.c` | the PCM runtime and the `Backend` trait drivers implement |
| `virtio_snd.rs` | `sound/virtio/` | the virtio-sound driver |

**hw_params.** alsa-lib negotiates parameters by sending a configuration space (masks and intervals) through `HW_REFINE` repeatedly, then picks values through `HW_PARAMS`. The printed ranges (`--dump-hw-params`, `aplay -v`) depend on every rule and every rounding step. `params.rs` is a direct port of Linux's 20 standard rules in Linux's order, the rule-stamp loop in `constrain_params_by_rules`, the interval arithmetic (`mul`, `div`, `muldivk`, `mulkdiv`, with open bounds), Linux's `choose` order, and the 53-entry format table. The driver supplies a `Hw` record, the counterpart of `snd_pcm_hardware`. For virtio, that record is computed the way Linux's `virtsnd_pcm_build_hw` does it, from the device's format and rate bits and the module defaults (160 ms buffer, 2 to 16 periods, 10 to 80 ms periods).

**The runtime.** `pcm.rs` keeps Linux's state machine (OPEN, SETUP, PREPARED, RUNNING, XRUN, DRAINING, PAUSED) and Linux's pointer model: `hw_ptr` and `appl_ptr` count frames modulo a `boundary` (the buffer size doubled while it fits in a signed long), so `avail` and `delay` match Linux to the frame. `update_hw_ptr0`, `update_state`, `playback_silence` and the transfer loop are ports of the Linux functions, with nanosecond time in place of jiffies. Start threshold, stop threshold, `avail_min` wakeups, blocking and `O_NONBLOCK` transfers (`EAGAIN`), poll (`POLLOUT|POLLWRNORM` when `avail >= avail_min`, `POLLERR` after an xrun), `SYNC_PTR` in both directions, `STATUS`/`STATUS_EXT`, `DELAY`, `HWSYNC`, `REWIND`/`FORWARD`, `PAUSE`, `XRUN`, `CHANNEL_INFO` and the timestamps all follow Linux.

**The ring buffer** is physically contiguous pages, allocated at `HW_PARAMS` (one buddy allocation, with the pages past the buffer handed back) and reference-counted as a whole: the runtime, every message queued to the device and every user mapping hold their own reference, so the pages go back only when the last of them lets go. User space maps it at offset 0. Each `mmap` gets its own mapping object tied to the ring of that moment, and while any mapping exists `HW_PARAMS` and `HW_FREE` fail with `EBADFD` and the substream stays busy after `close`, as on Linux. The status and control records at offsets `0x80000000` and `0x81000000` are refused with `ENXIO`, so alsa-lib uses `SYNC_PTR` for every pointer update. The output is the same, at the cost of one extra ioctl per transfer.

**Drain** waits until the device has played everything up to `appl_ptr`. The device may still have periods queued past that point, so drain first overwrites the ring from `appl_ptr` to the end of the free space with the format's silence. That is why the recorded tone ends at exactly 2.000 s and no stale audio follows it.

**The driver interface** (`pcm::Backend`) is a capability record plus these operations: `hw_params`, which receives the format, the period and buffer sizes and the ring's physical address; then `prepare`, `trigger` (start, stop, pause push and release), `pointer`, `hw_free` and `sync_stop`. The driver calls `Substream::period_elapsed()` from its interrupt handler, and the core then reads `pointer()` to update `hw_ptr`. This fits both kinds of hardware:

| | virtio-sound | Intel HDA (Stage 3) |
|---|---|---|
| position | counts completed periods | reads the stream's LPIB register |
| buffer | one virtqueue message per period, pointing into the ring | a buffer descriptor list over the same contiguous ring |
| interrupts | a used-ring MSI-X per completed message | an IOC interrupt per BDL entry |
| `trigger(Stop)` in interrupt context | yes: the STOP request is queued without waiting | yes: a register write |

A driver whose `trigger` must sleep can declare `nonatomic() = true`. The core then records stops found in interrupt context (an xrun, or the end of a drain) and issues them from the next process-context call.

**The virtio driver** probes `1af4:1059`, negotiates `VIRTIO_F_VERSION_1`, and sets up the control, event, tx and rx queues through the existing `virtio.rs` transport. Completions on tx and rx share one MSI-X vector. At probe it asks for every stream's `PCM_INFO`, and each stream becomes a substream on the PCM device named by the stream's HDA node id. Control requests are polled with a 1 s timeout, from process context only, with no spinlock held (a sleeping mutex keeps them in order). `START` queues every period of the ring in order, and each completion advances the position by one period, calls `period_elapsed`, and queues the period again while the stream runs. This works because QEMU copies a message's data when it starts playing that message, not when the message is queued, so a period queued again right away still carries what the application writes into it in time. `sync_stop` sends `RELEASE` and waits until the device has returned every message, as Linux does.

## Problems found while testing

After an underrun, the next stream on the same device played 0.2 s (one full ring) faster than real time. In the first version, the core recorded the xrun in the interrupt handler but sent `STOP` only at the application's next ioctl, which in the underrun test came 0.5 s later. During that time QEMU kept the voice running with nothing queued, and its audio clock later caught up on the next stream. Linux stops within one period, from a work item. Ferrite has no kernel threads, so the virtio driver now sends `STOP` without waiting for the reply. Requests on the control queue are handled in order, so a later `RELEASE` or `START` still lands after the `STOP`. The PCM core now stops the device inside the interrupt handler.

A `PREPARE` right after a `DROP` sometimes failed with `EBADFD`, after a 1 s wait. The latency benchmark below found it, because each of its runs is a `START`, a wait for the first period, then a `DROP` and a `PREPARE`, and half of those runs failed. A period re-queued by a completion just before the stop is announced on the tx queue, and QEMU may handle the control queue's `RELEASE` before it takes that message off the tx queue. `RELEASE` returns only messages the device has taken, so the late message stayed on the stopped stream until the next `RELEASE`. `sync_stop` now sends `RELEASE` again every 20 ms while messages are still out, for up to 1 s.

## Proofs

All runs use QEMU 11 with `-device virtio-sound-pci` and `-audiodev wav`, pinned to CPUs 16-23. `scripts/wavcheck.py` reads channel 0 of the recorded WAV file.

**The 440 Hz tone (`scripts/sound-smoke.sh ferrite virtio`).** This plays `aplay -D hw:0,0 /tone.wav` (2.0 s, 48 kHz S16_LE stereo), then 1 s of `plughw:0,0` at 44100 Hz mono. Three runs in a row, plus one with `SMP=4`:

```
wavcheck: PASS build/sound-smoke/out-ferrite-virtio-tone.wav: 440.00 Hz, rms 0.354, other-than-tone -89.2 dB, tone 2.000 s starting at 0.000 s of 2.993 s, 0 gaps
wavcheck: PASS build/sound-smoke/out-ferrite-virtio-tone.wav: 440.00 Hz, rms 0.354, other-than-tone -89.2 dB, tone 2.000 s starting at 0.000 s of 2.994 s, 0 gaps
wavcheck: PASS build/sound-smoke/out-ferrite-virtio-tone.wav: 440.00 Hz, rms 0.354, other-than-tone -89.2 dB, tone 2.000 s starting at 0.000 s of 2.997 s, 0 gaps
wavcheck: PASS build/sound-smoke/out-ferrite-virtio-tone.wav: 440.00 Hz, rms 0.354, other-than-tone -89.2 dB, tone 2.000 s starting at 0.000 s of 3.002 s, 0 gaps   (SMP=4)
```

**Other paths**, each run alone with `CMDS=`:

| Command | Result on ferrite | Linux 7.3.6 |
|---|---|---|
| `aplay /tone.wav` (default device: alsa-lib's plug over hw for this card) | rc 0; 440.01 Hz, 1.999 s, 0 gaps, other-than-tone -66.5 dB | not measured |
| `speaker-test -D hw:0,0 -c 2 -t sine -f 440 -l 1` | rc 0; 440.07 Hz, 3.000 s, 0 gaps, -79.6 dB | identical numbers |
| `aplay -D plughw:0,0 -r 44100 -f S16_LE -c 1 -d 1 /dev/zero` | rc 0 | rc 0 |

**Same output as Linux.** One script ran these commands under Linux 7.3.6 and under ferrite:

- `cat /proc/asound/cards`
- `cat /proc/asound/pcm`
- `aplay -l`
- `aplay -D hw:0,0 --dump-hw-params ...`
- `aplay -v /tone.wav` on the default device

The 74 lines between the markers are byte-for-byte identical (`diff` prints nothing). The dump that both kernels print:

```
ACCESS: MMAP_INTERLEAVED RW_INTERLEAVED
FORMAT: S8 U8 S16_LE U16_LE S32_LE U32_LE FLOAT_LE
SUBFORMAT: STD MSBITS_MAX
SAMPLE_BITS: [8 32]
FRAME_BITS: [8 64]
CHANNELS: [1 2]
RATE: [5512 384000]
PERIOD_TIME: (18 44586358)
PERIOD_SIZE: [7 245760]
PERIOD_BYTES: [50 245760]
PERIODS: [2 16]
BUFFER_TIME: (36 89172715)
BUFFER_SIZE: [14 491520]
BUFFER_BYTES: [50 491520]
TICK_TIME: ALL
```

`aplay -v` on the default device also matches, down to `buffer_size 24000`, `period_size 6000` and `boundary 6755399441055744000`.

**C tests (`scripts/sound-smoke.sh ferrite virtio tests`).** These are in `user/sound/` and link against the host's libasound. The first three are below; the seven added for the code review are under "Review fixes". Linux passes the same three tests with the same counts. Linux's drain times are 0.992 s and 1.000 s, against 0.995 s and 1.002 s on ferrite.

| Test | What it checks | Ferrite output |
|---|---|---|
| `pcm_nonblock` | 1 s through `snd_pcm_writei` on an `O_NONBLOCK` PCM: a full ring gives `-EAGAIN`; it waits alternately with `poll()` on the PCM's descriptors and with `snd_pcm_wait`; a non-blocking drain gives `-EAGAIN` | PASS: 16 EAGAIN, 8 poll wakeups, 8 snd_pcm_wait wakeups, drained after 0.995 s |
| `pcm_xrun` | plays 0.2 s, stalls 0.5 s; the next write must give `-EPIPE` in XRUN, and `snd_pcm_prepare` must recover | PASS: RUNNING before the stall, -EPIPE in XRUN (avail 4800 of 4800), PREPARED after prepare, 0.2 s more played and drained |
| `pcm_mmap` | 1 s of `MMAP_INTERLEAVED` through `snd_pcm_mmap_begin`/`commit`, with an explicit start | PASS: 17 commits, 16 wakeups, drained after 1.002 s |

The tests also pass in other orders. One run went xrun, mmap, nonblock, xrun, mmap, and every test passed with the expected timing.

**Start latency and period wakeups (`pcm_latency`, also in the tests mode).** The test uses raw ioctls, S16_LE stereo at 48 kHz, 10 ms periods and 4 periods per ring. It makes 20 starts of a prefilled ring and times the gap from the `START` ioctl to the first `STATUS` that shows `hw_ptr` moved. It then plays 3 s paced by `poll()` and records the spacing of the period wakeups. Both kernels ran under the same QEMU configuration, pinned to CPUs 16-19:

| | ferrite, 1 CPU | Linux 7.3.6, 1 CPU | ferrite, 4 CPUs | Linux 7.3.6, 4 CPUs |
|---|---|---|---|---|
| `START` to first position change, median (min, max) | 10.05 ms (6.31, 10.09) | 9.96 ms (5.04, 9.99) | 10.06 ms (5.46, 10.12) | 9.93 ms (2.01, 9.99) |
| wakeup spacing: mean, standard deviation | 10.021 ms, 0.590 ms | 10.001 ms, 0.589 ms | 10.030 ms, 0.592 ms | 10.032 ms, 0.094 ms |
| largest deviation from 10 ms | 9.995 ms | 9.983 ms | 9.995 ms | 0.991 ms |

QEMU sets most of these numbers, not the guest. virtio-sound reports position only when a period comes back, so the first position change is the first period completion, about one period after `START` on both kernels. The wakeup spacing follows QEMU's audio timer, which sometimes returns two periods together, so a largest deviation near one period appears on both kernels. The one Linux run at 4 CPUs without such a pair (standard deviation 0.094 ms) is a single run, not a trend. Ferrite's mean spacing is 0.2 % longer than 10 ms in three runs out of four. That is about 6 ms over 3 s, close to the noise in these runs. The guest code under test is the interrupt-to-wakeup path, and it costs microseconds, far below QEMU's millisecond timer. Measuring it needs a device whose position moves in steps much finer than a period.

**No regressions.** `cargo build` in `kernel/` finishes with 0 warnings. `cargo build --features nvidia` also finishes with 0 warnings. `taskset -c 16-23 ./scripts/compare.sh` prints `PASS 30/30`.

## Not implemented

| Missing | Effect |
|---|---|
| Intel HDA driver (Stage 3) | no sound on `ich9-intel-hda` or real hardware yet |
| mixer controls | `ELEM_LIST` reports 0 elements, so `amixer` shows an empty mixer; virtio-sound has no controls in QEMU anyway |
| `/dev/snd/timer`, sequencer, rawmidi, hwdep | no nodes; the control device answers hwdep enumeration with -1 and rawmidi/UMP with `ENOTTY`, as Linux does without those modules |
| status/control mmap | refused; alsa-lib falls back to `SYNC_PTR` |
| non-interleaved access, linked streams, suspend/resume | `WRITEN`/`READN` give `EINVAL` (virtio offers only interleaved access), `LINK` gives `EOPNOTSUPP`, `RESUME` gives `ENOSYS` |
| more than one substream per direction | each PCM device has at most one playback and one capture substream |
| capture | built and wired, but untested: QEMU's wav backend has no input |

**Limits to know.**

- The position moves in whole periods, because virtio reports nothing finer. Linux has the same limit.
- Control requests are polled for up to 1 s. No lock with interrupts off is held while polling, but the calling thread spins rather than sleeping until the device answers.
- The free-running queueing relies on QEMU reading a message's data when it plays it. If a device copied data at queue time instead, it would play stale periods, and the fix would be Linux's approach of queueing a period only once the application has filled it.
- `/proc/asound/devices` lists only the nodes ferrite creates. Linux's file also lists the timer and other devices from loaded modules.

## Review fixes

An independent review of the first version found the problems below. Each fix has a regression test in `user/sound/` that the `tests` mode runs; `raw.h` issues the ioctls directly where several threads share one PCM. All ten tests pass on ferrite and on Linux 7.3.6, with one CPU and with `SMP=4`. The pre-review kernel (9ba90a4) fails six of the seven new tests, three of them with a kernel panic; only `pcm_stress` passes there.

| Finding | Fix | Test, and what the pre-review kernel did |
|---|---|---|
| A blocked write kept the old frame size after another thread's `HW_PARAMS`, so it overran the new ring (or, for capture, copied out kernel memory) | the transfer reads frame size, ring and buffer size again after every wait, and copies through a bounds-checked slice of a ring it holds a reference to | `pcm_hwparams_race`: page-fault panic in `mm/vm.rs` |
| Wakeups ran with the PCM lock held; waking an epoll instance takes its lock, whose readiness scan takes the PCM lock | wakeups are collected and issued after the lock is released (`RtGuard`), as `fs/pipe.rs` does | `pcm_epoll` (`SMP=4`): spinlock deadlock panic |
| The ring could be freed while the device still held messages pointing into it: `sync_stop` forgot a failed `RELEASE`, `HW_PARAMS` freed the ring before the in-flight check, and a completion could queue a message after a stop | each queued message holds a reference to its ring; the transfer flag is tested and the message queued under one lock; `stopped` is cleared only after a successful flush | `pcm_stress` (passed before too: QEMU always answers `RELEASE`) |
| A data mapping outlived `close`, `HW_FREE` and `HW_PARAMS`, and could fault in a later ring's pages | mapping accounting through a per-mapping object (see below); `snd_pcm_mmap_data`'s checks at `mmap` time | `pcm_mmap_life`: mapped with RW access, freed the ring under the mapping, reopened while mapped |
| Write and drain timeouts covered the whole wait, so a long pause ended a write with `EIO` | a new timeout at every wakeup; `PAUSED` keeps waiting, as in Linux's `wait_for_avail` and `snd_pcm_drain` | `pcm_pause_wait`: the write returned after 0.30 s with 13200 of 48000 frames |
| `DRAIN` held the operation mutex while waiting, so `STATUS` and `DROP` from other threads blocked | the drain waits without the mutex; `DROP` ends it at once | `pcm_drain_drop`: `STATUS` blocked until the drain ended (0.99 s) |
| `START` on empty playback gave `EPIPE` even with `stop_threshold` at the boundary; non-blocking `DRAIN` gave 0; `STATUS_EXT` offset overflow; a blocking control read gave `EAGAIN` | Linux's `snd_pcm_playback_data` rule; `EAGAIN` after starting the drain; checked arithmetic (`EFAULT`); the read sleeps until an event or a signal | `pcm_abi`: kernel panic at the old `pcm.rs:719` |
| virtio: descriptor ids from the device were not bounds-checked, completion status and capture length ignored, `inflight` could underflow, node ids >= 8 collided on minors, sub-byte formats gave a frame size of 0 | all checked; such streams and formats are skipped at probe | none: QEMU never sends these |

Two review points stay as they were. `STATUS` reports a delay of 0 for capture in DRAINING; that matches Linux's `snd_pcm_status64`, which reports a delay only while `snd_pcm_running`, and that is false for capture in DRAINING. And control requests still poll: the only one sent from interrupt context is `STOP`, which is queued without waiting, so no interrupt path waits for the device.

`pcm_hwparams_race` accepts two outcomes. Linux's virtio driver queues data as soon as it is written, so it refuses the new `HW_PARAMS` with `EBADFD` and the writer returns the 48000 frames it wrote. Ferrite's driver queues only from `START`, so it accepts the new setup, and the writer finishes in the new format into the new ring (96000 one-byte frames, `appl_ptr` 48000).

```
pcm_abi: PASS START empty -32, with stop_threshold=boundary 0 (RUNNING); bad pointers STATUS_EXT -14 SYNC_PTR -14 WRITEI -14; non-blocking DRAIN empty -11 (SETUP), with data -11 (DRAINING); control read unsubscribed -77, short -22, non-blocking -11, blocking -4 after 1.0 s
pcm_hwparams_race: PASS writer blocked 1 in state PREPARED; HW_PARAMS 0, SW_PARAMS 0, PREPARE 0, START 0 under it; write returned 96000 frames (err 0) 0.9 s later; state RUNNING, appl_ptr 48000; the write went on in the new format
pcm_drain_drop: PASS STATUS during the drain answered in under 50 ms with state DRAINING; DROP 0; DRAIN returned 0 under 50 ms after it (0.20 s after it began); state SETUP
pcm_pause_wait: PASS PAUSE 0 (state PAUSED), writer still blocked after 600 ms paused: yes, PAUSE release 0; write returned 48000 frames (err 0) after 1.50 s
pcm_mmap_life: PASS mmap with RW access -22, too long -22, past the end -22, whole ring 0; while mapped HW_FREE -77, HW_PARAMS -77; open after close while mapped -16; after munmap open 0, HW_PARAMS 0, mmap 0, HW_FREE 0
pcm_epoll: PASS 96000 frames in 2.003 s, 36 epoll wakeups, 0 epoll timeouts, other threads ran SW_PARAMS/STATUS and epoll loops
pcm_stress: PASS 40 rounds of open/play/stop/reconfigure/close in 0.01 s
```

## Changes outside the sound files

`Inode` (`kernel/src/fs/mod.rs`) gains `mmap_object(off, len, prot)`, which returns `None` by default. `sys_mmap` (`kernel/src/syscall/mm.rs`) asks a character device for it first. If the device returns an object, the mapping holds that object instead of the inode, so it serves the pages and is dropped with the last piece of the mapping. The PCM uses this to count its mappings and to tie each one to the ring it mapped. Every other character device returns `None` and goes through the old path unchanged.
