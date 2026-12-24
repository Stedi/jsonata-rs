//go:build linux || darwin

package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"runtime"
	"syscall"
	"time"

	"github.com/recolabs/gnata"
)

func run(inputPath, expression, expectedPath string) error {
	expr, err := gnata.Compile(expression)
	if err != nil {
		return err
	}
	input, err := os.ReadFile(inputPath)
	if err != nil {
		return err
	}

	var before, after syscall.Rusage
	if err := syscall.Getrusage(syscall.RUSAGE_SELF, &before); err != nil {
		return err
	}
	start := time.Now()
	value, err := expr.EvalBytes(context.Background(), input)
	if err != nil {
		return err
	}
	output, err := json.Marshal(value)
	if err != nil {
		return err
	}
	elapsed := time.Since(start)
	if err := syscall.Getrusage(syscall.RUSAGE_SELF, &after); err != nil {
		return err
	}
	runtime.KeepAlive(input)
	cpu := after.Utime.Nano() + after.Stime.Nano() - before.Utime.Nano() - before.Stime.Nano()
	peak := after.Maxrss
	if runtime.GOOS == "linux" {
		peak *= 1024
	}

	expected, err := os.ReadFile(expectedPath)
	if err != nil {
		return err
	}
	if !bytes.Equal(output, expected) {
		return errors.New("output differs from the generated reference")
	}
	return json.NewEncoder(os.Stdout).Encode(map[string]any{
		"seconds": elapsed.Seconds(), "cpu": float64(cpu) / 1e9, "peak_bytes": peak,
	})
}

func main() {
	if err := run(os.Args[1], os.Args[2], os.Args[3]); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
