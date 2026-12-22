// which-real: show every copy of a command on PATH and which one the overlay hides.
//
//	which-real ls        -> /bin/ls (the real one)
//	which-real -a ls     -> all copies, overlay ones marked
package main

import (
	"flag"
	"fmt"
	"os"

	"termtools/overlay"
)

func main() {
	all := flag.Bool("a", false, "list every match on PATH, marking overlay shadows")
	flag.Usage = func() { fmt.Fprintln(os.Stderr, "usage: which-real [-a] <command>..."); flag.PrintDefaults() }
	flag.Parse()
	if flag.NArg() == 0 {
		flag.Usage()
		os.Exit(2)
	}
	rc := 0
	for _, name := range flag.Args() {
		if *all {
			matches := overlay.All(name)
			if len(matches) == 0 {
				fmt.Fprintf(os.Stderr, "%s: not found\n", name)
				rc = 1
			}
			for _, p := range matches {
				tag := ""
				if overlay.Shadowed(p) {
					tag = "  [overlay]"
				}
				fmt.Println(p + tag)
			}
			continue
		}
		p, err := overlay.Real(name)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			rc = 1
			continue
		}
		fmt.Println(p)
	}
	os.Exit(rc)
}
