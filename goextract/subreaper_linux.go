//go:build linux

package main

import "syscall"

// enableLinuxChildSubreaper marks the short-lived `goextract` subprocess itself (never the host
// process) as a Linux child subreaper so any reparented `go list` or wrapper descendants remain
// within the `goextract` process tree while it runs and reparent to init once `goextract` exits.
// Keeping reparented extraction descendants inside the host's descendant tree allows the host's
// Linux FIFO guard to inspect `/proc/<pid>/task/<tid>/syscall` even on kernels where `wchan` is
// unavailable (`CONFIG_KALLSYMS=n`) and Yama `ptrace_scope >= 1`, without mutating host-process
// subreaper state or relaxing `unsafe_code = "forbid"`.
func enableLinuxChildSubreaper() {
	const prSetChildSubreaper = 36
	_, _, _ = syscall.Syscall6(syscall.SYS_PRCTL, prSetChildSubreaper, 1, 0, 0, 0, 0)
}
