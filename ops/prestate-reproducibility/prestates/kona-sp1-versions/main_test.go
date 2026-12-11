package main

import (
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
)

const goodHash = "0x1111111111111111111111111111111111111111111111111111111111111111"

func TestKonaSP1RegistrySelection(t *testing.T) {
	registry := []byte(`[[prestates."0.0.5"]]
type = "kona-sp1"
hash = "` + goodHash + `"
[[prestates."0.0.5"]]
type = "cannon64-kona"
hash = "other"
[[prestates."0.0.4"]]
type = "kona-sp1"
hash = "` + goodHash + `"
[[prestates."0.0.5-rc.1"]]
type = "kona-sp1"
hash = "` + goodHash + `"
`)
	versions, err := selectKonaSP1Versions(registry, nil)
	require.NoError(t, err)
	require.Equal(t, []string{"0.0.4", "0.0.5", "0.0.5-rc.1"}, versions)
	empty, err := selectKonaSP1Versions([]byte(`[[prestates."0.0.5"]]
type = "cannon64-kona"
hash = "other"
`), nil)
	require.NoError(t, err)
	require.Empty(t, empty)
}

func TestKonaSP1RegistrySelectionRejectsInvalid(t *testing.T) {
	cases := map[string]string{
		"duplicate": `[[prestates."0.0.5"]]
type = "kona-sp1"
hash = "` + goodHash + `"
[[prestates."0.0.5"]]
type = "kona-sp1"
hash = "` + goodHash + `"
`,
		"malformed hash": `[[prestates."0.0.5"]]
type = "kona-sp1"
hash = "0x1234"
`,
		"uppercase hash": `[[prestates."0.0.5"]]
type = "kona-sp1"
hash = "0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
`,
		"zero hash": `[[prestates."0.0.5"]]
type = "kona-sp1"
hash = "0x` + strings.Repeat("0", 64) + `"
`,
		"invalid version": `[[prestates."../0.0.5"]]
type = "kona-sp1"
hash = "` + goodHash + `"
`,
		"invalid TOML": `[[prestates."0.0.5"]
`,
	}
	for name, registry := range cases {
		t.Run(name, func(t *testing.T) {
			_, err := selectKonaSP1Versions([]byte(registry), nil)
			require.Error(t, err)
		})
	}
}

func TestKonaSP1TagSelection(t *testing.T) {
	registry := []byte(`[[prestates."0.0.1"]]
type = "kona-sp1"
hash = "` + goodHash + `"
[[prestates."1.0.0"]]
type = "kona-sp1"
hash = "` + goodHash + `"
[[prestates."0.0.2-rc.3"]]
type = "kona-sp1"
hash = "` + goodHash + `"
`)
	tags := []string{
		"kona-sp1-program/v0.0.1",
		"kona-sp1-program/v0.0.2-rc.2",
		"kona-sp1-program/v0.0.2-rc.3",
		"kona-sp1-program/v0.1.0-rc.2",
		"kona-sp1-program/v1.0.0-rc.1",
		"kona-sp1-program/v1.0.0",
		"kona-sp1-program/v1.1.0-rc.1",
	}
	versions, err := selectKonaSP1Versions(registry, tags)
	require.NoError(t, err)
	// Exempt tags are selected only when registered.
	require.Equal(t, []string{"0.0.1", "0.0.2-rc.2", "0.0.2-rc.3", "1.0.0", "1.0.0-rc.1", "1.1.0-rc.1"}, versions)
}

func TestKonaSP1TagSelectionRejectsInvalid(t *testing.T) {
	for _, tag := range []string{"kona-sp1-program/v../1.0.0", "kona-client/v1.0.0", "kona-sp1-program/1.0.0"} {
		t.Run(tag, func(t *testing.T) {
			_, err := selectKonaSP1Versions(nil, []string{tag})
			require.Error(t, err)
		})
	}
}
