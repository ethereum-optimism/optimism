package main

import (
	"flag"
	"fmt"
	"os"
	"regexp"
	"sort"
	"strings"

	"github.com/ethereum-optimism/optimism/ops/prestate-reproducibility/prestates"
)

var versionPattern = regexp.MustCompile(`^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$`)
var hashPattern = regexp.MustCompile(`^0x[0-9a-f]{64}$`)

const tagPrefix = "kona-sp1-program/v"

// unregisteredTags are releases tagged before registration was enforced; every other tag
// must have a registry entry.
var unregisteredTags = map[string]bool{
	"0.0.2-rc.1": true,
	"0.0.2-rc.3": true,
	"0.1.0-rc.1": true,
	"0.1.0-rc.2": true,
}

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
// every tag outside unregisteredTags, so an unregistered tag fails verification.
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
		if !ok || !versionPattern.MatchString(version) {
			return nil, fmt.Errorf("invalid kona-sp1-program tag %q", tag)
		}
		if !unregisteredTags[version] {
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
