# SMP plan

The draft below was reviewed by an independent critic on 2026-12-03. The critique changed the plan: correctness comes first, on one global run queue, and LLFree, CortenMM, EEVDF and the RCU dentry cache wait for a measurement that shows a need. The revised plan is at the end; the draft stays for the record.

## Draft

This plan takes ferrite from one CPU to all 24 threads of the i7-13700 while it stays as fast as or faster than Linux. It is assembled from `2026-12-design-research.md`. Each step lands with a test, and `compare.sh` plus `bench.sh` must still pass and not regress.

1. **Bring up the other CPUs.**
   - **What:** start the application processors with INIT-SIPI-SIPI from a low-memory trampoline.
   - **Per-CPU state:** each CPU gets its own `PerCpu`, GDT, TSS, IDT load, x2APIC, TSC-deadline timer, `TSC_AUX = cpu id` (for vDSO getcpu), FSGSBASE/SMEP/SMAP/PCID/XSAVE, and a 64 KiB boot stack.
   - **Topology:** CPUID leaf 0x1A gives core type (P or E), and leaf 0x1F gives SMT siblings.
   - **Test:** under QEMU `-smp 4`, every CPU reports in and idles.
2. **Locks and per-CPU primitives.**
   - **What:** a ticket spinlock replaces the test-and-set lock while keeping the IRQ-saving API.
   - **Also:** `preempt_disable`-style per-CPU access, an IPI layer (reschedule, TLB shootdown, call-function), and TLB shootdown for munmap/mprotect/COW across the CPUs where an mm is active (a per-mm CPU mask).
   - **PCID:** per-CPU PCID assignment with a generation counter, replacing global PCIDs.
3. **Scheduler.**
   - **Run queues:** one per CPU, EEVDF-lite with vruntime, lag and deadline in a BTree; base slice 2.8 ms.
   - **Wakeups:** placement in ITMT order (idle P-core, then E-core, then P sibling), a lock-free remote wake list, and MWAIT idle polling on the need-resched flag.
   - **Balancing:** idle CPUs pull from the busiest queue.
   - **Syscalls:** `sched_setaffinity`, `sched_getaffinity` and `getcpu` become real.
   - **Test:** a thread-ping-pong and fairness microbenchmark against Linux at `-smp 4` and `-smp 8`.
4. **Wait queues and epoll.**
   - **Wait queues:** callback entries with an exclusive flag, a poll key and RAII registration.
   - **epoll:** callback-driven with a ready list, weak file references, EPOLLET, EPOLLONESHOT and EPOLLEXCLUSIVE.
   - **Fixes:** the two epoll bugs. Pipes get split reader/writer queues.
5. **Futex rework.** Per-process hash for private futexes and a global hash for shared ones. Waiters live on the stack. Requeue becomes atomic, user memory is read with faults disabled and retried, and `futex_waitv` is added.
6. **Memory for SMP.**
   - **Faults:** mm lock taken as reader, a lock per page-table page, zeroing before locking.
   - **Allocators:** per-CPU sheaves for the heap; LLFree-style page allocator with kernel/user groups; `rep stosb` zeroing.
7. **Timers and FPU.** Per-CPU intrusive timers. FPU restore deferred to return to user. Mitigations: eIBRS with BHI_DIS_S, and VERW on exit only when running on an E-core.
8. **Dentry cache.** Quiescent-state RCU, then an RCU-walk dentry cache with capped negative entries.

Open questions for the critique:
- Is the order right, given that CUDA (many threads, futex-heavy, GPU interrupts) is the driving workload?
- Which of these does a 24-thread desktop actually need, and which are cargo-culted from servers?
- Where is the plan more complex than the gain justifies?

## Critique findings (2026-12-03)

The draft spent most of its length on scalability and two bullets on correctness. The code has about 15 single-CPU assumptions, and three of them break as soon as a second CPU runs:
- **Stale-stack race:** `sched.rs` re-queues `prev` and drops the run-queue lock before `switch_stack` saves its registers, so another CPU can resume it from a stale stack pointer. Linux closes this with `p->on_cpu` ([core.c](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/core.c)).
- **IPI deadlock:** every `SpinLock` disables interrupts, including the mm lock, so a CPU waiting on a TLB-shootdown IPI while others spin with interrupts off deadlocks ([smp.c](https://github.com/torvalds/linux/blob/v6.12/kernel/smp.c)).
- **Local-only TLB flushes:** fork, copy-on-write, mprotect, munmap (frees before any remote flush) and PCID reuse.

Also missing: per-CPU PAT/CR4/syscall MSRs, IST stacks for NMI and #MC, exec waiting for sibling threads, an honest membarrier, cross-CPU kick IPIs for signals, MSI-X with affinity, panic stopping other CPUs, and disabling Linux's KVM paravirt features for fair benchmarks.

## Revised plan

| # | Step | Test | Lines |
|---|------|------|-------|
| 0 | Debug aids: spin timeout naming the holder CPU, in-interrupt counter, panic stops other CPUs | injected deadlock panics cleanly | 150 |
| 1 | Start the APs idle; one per-CPU init (CR4, PAT, syscall MSRs, XCR0, PCIDE, x2APIC, TSC_AUX); per-CPU GDT/TSS/IST; TSC_ADJUST check | `-smp 4` and `-smp 24` report in; `compare.sh` unchanged | 350 |
| 2 | Scheduler correctness on one global queue: per-CPU current/idle/resched, `on_cpu`, CAS task state, reschedule and kick IPIs, per-CPU timers | `compare.sh` at `-smp 4/8`; ping-pong; signal to a spinning thread; overcommitted vCPUs | 300 |
| 3 | TLB and mm: `IrqSpinLock` separate from a plain `SpinLock`; shootdown with per-mm generations; gather-then-free; kernel page-table lock; futex key under the mm lock; exec waits for threads; real membarrier | munmap race, fork-write, PCID churn | 350 |
| 4 | Expose the CPUs: affinity, getcpu, /proc, /sys, NVIDIA CPU count | `nproc`, `os.cpu_count()` | 100 |
| 5 | Scalability, each gated on a benchmark against Linux: per-CPU queues, futex buckets, per-CPU page cache, heap free-list cache, sleeping mm lock | hackbench, futex bench, will-it-scale | ~760 |
| 6 | GPU: MSI-X, interrupt affinity, RM bottom-half thread; on bare metal, P/E-core placement and MWAIT | CUDA on bare metal | ~400 |
