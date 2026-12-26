package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"strconv"
	"time"

	"github.com/recolabs/gnata"
)

type workload struct {
	ID    string
	Expr  string
	Input string
}

func measure(w workload, minimum time.Duration) error {
	expr, err := gnata.Compile(w.Expr)
	if err != nil {
		return err
	}
	input := json.RawMessage(w.Input)
	iterations := 1
	calibrated := minimum == 0
	for {
		var output []byte
		start := time.Now()
		for i := 0; i < iterations; i++ {
			value, err := expr.EvalBytes(context.Background(), input)
			if err != nil {
				return err
			}
			output, err = json.Marshal(value)
			if err != nil {
				return err
			}
		}
		elapsed := time.Since(start)
		if calibrated {
			return json.NewEncoder(os.Stdout).Encode(map[string]any{
				"id": w.ID, "iterations": iterations, "elapsed": elapsed.Nanoseconds(), "output": string(output),
			})
		}
		calibrated = elapsed >= minimum
		if !calibrated {
			iterations *= 2
		}
	}
}

func main() {
	ns, err := strconv.ParseInt(os.Args[1], 10, 64)
	if err != nil {
		panic(err)
	}
	var workloads []workload
	if err := json.NewDecoder(os.Stdin).Decode(&workloads); err != nil {
		panic(err)
	}
	for _, w := range workloads {
		if err := measure(w, time.Duration(ns)); err != nil {
			fmt.Fprintf(os.Stderr, "%s: %v\n", w.ID, err)
			os.Exit(1)
		}
	}
}
