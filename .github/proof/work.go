package main

import "C"
import (
	"runtime"
	"time"
)

var sink []byte

//go:noinline
func rec(d int, buf *[64]byte) int {
	var local [96]byte
	local[d%96] = byte(d)
	if d == 0 {
		return int(local[0]) + int(buf[0])
	}
	return rec(d-1, buf) + int(local[d%96])
}

func worker(seed int) {
	var b [64]byte
	i := seed
	for {
		i++
		_ = rec(4+(i%11), &b)
		if i%64 == 0 {
			sink = make([]byte, 1024)
			time.Sleep(time.Microsecond * 50)
		}
	}
}

func churn() {
	for {
		done := make(chan struct{})
		go func() { var b [64]byte; rec(8, &b); close(done) }()
		<-done
		runtime.GC()
	}
}

//export start_work
func start_work(n C.int) {
	for i := 0; i < int(n); i++ {
		go worker(i)
	}
	go churn()
}

func main() {}
