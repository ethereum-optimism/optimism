package main

import (
	"flag"
	"fmt"
	"os"
	"regexp"
	"sort"
	"strings"

	"golang.org/x/mod/semver"

	"github.com/ethereum-optimism/optimism/ops/prestate-reproducibility/prestates"
)

var versionPattern = regexp.MustCompile(`^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$`)
var hashPattern = regexp.MustCompile(`^0x[0-9a-f]{64}$`)

const tagPrefix = "kona-sp1-program/v"

// firstRegisteredTag is the oldest release whose tag must have a registry entry; earlier
// tags were never registered.
const firstRegisteredTag = "1.0.0-rc.1"

func main() {
	output := flag.String("output", "", "Write the fetched registry snapshot here")
	tagsFile := flag.String("tags", "", "File listing kona-sp1-program/v* tags, one per line")
	flag.Parse()
	if *output == "" || *tagsFile == "" {
		fmt.Fprintln(os.Stderr, "must specify --output and --tags")
		os.Exit(2)
	}
	tags, err := os.ReadFile(*tagsFile)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	data, err := prestates.FetchStandardPrestates()
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	versions, err := selectKonaSP1Versions(data, strings.Fields(string(tags)))
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	if err := os.WriteFile(*output, data, 0o600); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	for _, version := range versions {
		fmt.Println(version)
	}
}

// selectKonaSP1Versions returns the versions to rebuild: every kona-sp1 registry entry, plus
// every tag from firstRegisteredTag on, so an unregistered tag fails verification.
func selectKonaSP1Versions(data []byte, tags []string) ([]string, error) {
	registry, err := prestates.ParseReleases(data)
	if err != nil {
		return nil, err
	}
	selected := make(map[string]bool)
	for version, entries := range registry.Prestates {
		seen := false
		for _, entry := range entries {
			if entry.Type != "kona-sp1" {
				continue
			}
			if seen {
				return nil, fmt.Errorf("duplicate kona-sp1 prestate for version %s", version)
			}
			seen = true
			if !versionPattern.MatchString(version) {
				return nil, fmt.Errorf("invalid kona-sp1 version %q", version)
			}
			if !hashPattern.MatchString(entry.Hash) || strings.EqualFold(entry.Hash, "0x"+strings.Repeat("0", 64)) {
				return nil, fmt.Errorf("invalid kona-sp1 hash for version %s: %q", version, entry.Hash)
			}
			selected[version] = true
		}
	}
	for _, tag := range tags {
		version, ok := strings.CutPrefix(tag, tagPrefix)
		if !ok || !versionPattern.MatchString(version) || !semver.IsValid("v"+version) {
			return nil, fmt.Errorf("invalid kona-sp1-program tag %q", tag)
		}
		if semver.Compare("v"+version, "v"+firstRegisteredTag) >= 0 {
			selected[version] = true
		}
	}
	versions := make([]string, 0, len(selected))
	for version := range selected {
		versions = append(versions, version)
	}
	sort.Strings(versions)
	return versions, nil
}
