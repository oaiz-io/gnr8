//go:build linux

package main

import "syscall"

// enableLinuxChildSubreaper marks the short-lived `goextract` subprocess itself (never the host
// process) as a Linux child subreaper so any reparented `go list` or wrapper descendants remain
// within the `goextract` process tree while it runs and reparent to init once `goextract` exits.
func enableLinuxChildSubreaper() {
	const prSetChildSubreaper = 36
	_, _, _ = syscall.Syscall6(syscall.SYS_PRCTL, prSetChildSubreaper, 1, 0, 0, 0, 0)
}
