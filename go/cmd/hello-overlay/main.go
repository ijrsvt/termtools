// hello-overlay: proves the Go -> overlay pipeline works.
package main

import (
	"fmt"
	"os"
)

func main() {
	exe, _ := os.Executable()
	fmt.Printf("\x1b[35m░▒▓\x1b[0m hello from Go overlay \x1b[2m(%s)\x1b[0m\n", exe)
}
