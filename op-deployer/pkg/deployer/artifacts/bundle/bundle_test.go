package bundle

import (
	"archive/tar"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/forge"
)

const testCompileCache = `{
  "paths": {"artifacts": "forge-artifacts", "build_infos": "artifacts/build-info", "sources": "src", "libraries": ["lib"]},
  "files": {"src/A.sol": {}, "test/A.t.sol": {}, "lib/dep/src/Used.sol": {}}
}`

func writeFiles(t *testing.T, dir string, files map[string]string) {
	t.Helper()
	for name, content := range files {
		p := filepath.Join(dir, filepath.FromSlash(name))
		require.NoError(t, os.MkdirAll(filepath.Dir(p), 0o755))
		require.NoError(t, os.WriteFile(p, []byte(content), 0o644))
	}
}

// readArchive returns the regular files of a tar archive by name, and the names of its directories.
func readArchive(t *testing.T, data []byte) (map[string]string, []string) {
	t.Helper()
	files := make(map[string]string)
	var dirs []string
	tr := tar.NewReader(bytes.NewReader(data))
	for {
		hdr, err := tr.Next()
		if errors.Is(err, io.EOF) {
			return files, dirs
		}
		require.NoError(t, err)
		if hdr.Typeflag == tar.TypeDir {
			dirs = append(dirs, hdr.Name)
			continue
		}
		content, err := io.ReadAll(tr)
		require.NoError(t, err)
		files[hdr.Name] = string(content)
	}
}

func TestWrite(t *testing.T) {
	const artifact = `{"abi":[],"bytecode":{"object":"0x00"},"ast":{"absolutePath":"src/A.sol"},"devdoc":{"details":"a < b"},"id":3}`
	const buildInfo = `{"id":"abc","ast":{"kept":true}}`
	base := t.TempDir()
	writeFiles(t, base, map[string]string{
		CompileCacheFile:                      testCompileCache,
		"forge-artifacts/A.sol/A.json":        artifact,
		"forge-artifacts/B.sol/B.json":        `{"abi":[]}`,
		"artifacts/build-info/abc.json":       buildInfo,
		"src/A.sol":                           "contract A {}",
		"src/A.t.sol":                         "contract ATest {}",
		"test/A.t.sol":                        "contract ATest {}",
		"test/setup/Helper.sol":               "import {Test} from \"forge-std/Test.sol\";",
		"interfaces/IUnused.sol":              "interface IUnused {}",
		"deploy-config/devnet.json":           "{}",
		"book/index.md":                       "book",
		"lib/dep/LICENSE":                     "license",
		"lib/dep/foundry.toml":                "[profile.default]",
		"lib/dep/remappings.txt":              "dep/=src/",
		"lib/dep/src/Used.sol":                "contract Used {}",
		"lib/dep/src/Unused.sol":              "contract Unused {}",
		"lib/dep/test/Dep.t.sol":              "contract DepTest {}",
		"lib/dep/docs/README.md":              "docs",
		"lib/dep/lib/sub/LICENSE-MIT":         "nested license",
		"lib/dep/lib/sub/contracts/Other.sol": "contract Other {}",
	})

	var buf bytes.Buffer
	require.NoError(t, Write(&buf, base, nil, ""))
	files, dirs := readArchive(t, buf.Bytes())

	var stripped map[string]json.RawMessage
	require.NoError(t, json.Unmarshal([]byte(files["forge-artifacts/A.sol/A.json"]), &stripped))
	require.NotContains(t, stripped, "ast")
	var want map[string]json.RawMessage
	require.NoError(t, json.Unmarshal([]byte(artifact), &want))
	delete(want, "ast")
	require.Equal(t, want, stripped)
	require.Contains(t, files["forge-artifacts/A.sol/A.json"], "a < b", "the artifact keeps its text unescaped")
	require.Equal(t, `{"abi":[]}`, files["forge-artifacts/B.sol/B.json"], "an artifact without an AST is unchanged")

	// forge discards the cached artifacts without the compile cache or the build infos.
	require.Equal(t, testCompileCache, files[CompileCacheFile])
	require.Equal(t, buildInfo, files["artifacts/build-info/abc.json"])

	require.Contains(t, files, "src/A.sol")
	require.Contains(t, files, "test/A.t.sol", "a test that the build compiled is kept")
	require.NotContains(t, files, "src/A.t.sol", "a test outside the build is left out")
	require.NotContains(t, files, "book/index.md")
	require.NotContains(t, files, "test/setup/Helper.sol", "a Solidity file outside the build is left out")
	require.NotContains(t, files, "interfaces/IUnused.sol")
	require.Contains(t, files, "deploy-config/devnet.json")

	require.Contains(t, files, "lib/dep/src/Used.sol")
	require.Contains(t, files, "lib/dep/LICENSE")
	require.Contains(t, files, "lib/dep/foundry.toml")
	require.Contains(t, files, "lib/dep/remappings.txt")
	require.Contains(t, files, "lib/dep/lib/sub/LICENSE-MIT")
	require.Contains(t, files, "lib/dep/src/Unused.sol", "forge detects the remappings of a library from its Solidity files")
	require.Contains(t, files, "lib/dep/lib/sub/contracts/Other.sol")
	require.NotContains(t, files, "lib/dep/docs/README.md")
	require.NotContains(t, files, "lib/dep/test/Dep.t.sol", "a test of a library is left out")
	for _, dir := range dirs {
		require.NotRegexp(t, `^lib/.`, dir, "untar creates the library directories")
	}
}

func TestWrite_Errors(t *testing.T) {
	tests := []struct {
		name    string
		files   map[string]string
		exclude []string
		wantErr string
	}{
		{
			name:    "no compile cache",
			files:   map[string]string{"src/A.sol": "contract A {}"},
			wantErr: "build the contracts first",
		},
		{
			name:    "artifacts outside the project",
			files:   map[string]string{CompileCacheFile: `{"paths": {"artifacts": "/abs/forge-artifacts", "libraries": ["lib"]}}`},
			wantErr: "not a directory in the project",
		},
		{
			name:    "no artifacts path",
			files:   map[string]string{CompileCacheFile: `{"paths": {"libraries": ["lib"]}}`},
			wantErr: "not a directory in the project",
		},
		{
			name:    "bad exclude pattern",
			files:   map[string]string{CompileCacheFile: testCompileCache},
			exclude: []string{"["},
			wantErr: "invalid exclude pattern",
		},
		{
			name:    "exclude leaves out a part of the build",
			files:   map[string]string{CompileCacheFile: testCompileCache, "src/A.sol": "contract A {}"},
			exclude: []string{"src"},
			wantErr: "leave out src, a part of the build",
		},
		{
			name:    "bad artifact",
			files:   map[string]string{CompileCacheFile: testCompileCache, "forge-artifacts/A.sol/A.json": "["},
			wantErr: "strip the AST of forge-artifacts/A.sol/A.json",
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			base := t.TempDir()
			writeFiles(t, base, tt.files)
			require.ErrorContains(t, Write(io.Discard, base, tt.exclude, ""), tt.wantErr)
		})
	}
}

// TestWrite_CleansCachePaths checks that cache paths with a "./" or a trailing slash match.
func TestWrite_CleansCachePaths(t *testing.T) {
	base := t.TempDir()
	writeFiles(t, base, map[string]string{
		CompileCacheFile:         `{"paths": {"artifacts": "./forge-artifacts/", "libraries": ["lib/"]}, "files": {}}`,
		"forge-artifacts/A.json": `{"abi":[],"ast":{}}`,
		"lib/dep/README.md":      "docs",
	})
	var buf bytes.Buffer
	require.NoError(t, Write(&buf, base, nil, ""))
	files, _ := readArchive(t, buf.Bytes())
	require.NotContains(t, files["forge-artifacts/A.json"], "ast")
	require.NotContains(t, files, "lib/dep/README.md")
}

func TestWrite_Links(t *testing.T) {
	outside := filepath.Join(t.TempDir(), "secret")
	require.NoError(t, os.WriteFile(outside, []byte("secret"), 0o600))
	tests := []struct {
		name   string
		link   string
		target string
		// wantErr is the error of the pack, or "" when the bundle leaves the link out.
		wantErr string
	}{
		{name: "artifact to a file outside", link: "forge-artifacts/leak", target: outside, wantErr: "is a link"},
		{name: "artifacts directory", link: "forge-artifacts", target: t.TempDir(), wantErr: "is a link"},
		{name: "source outside the project", link: "src/Linked.sol", target: outside, wantErr: "is a link"},
		{name: "source in the project", link: "src/Linked.sol", target: "../other/Linked.sol", wantErr: "is a link"},
		{name: "artifact directory", link: "forge-artifacts/B.sol", target: t.TempDir(), wantErr: "is a link"},
		{name: "directory of sources", link: "lib/dep", target: "../other", wantErr: "is a link"},
		{name: "library remappings", link: "lib/dep/remappings.txt", target: "../../notes-file", wantErr: "is a link"},
		{name: "build infos", link: "artifacts/build-info", target: t.TempDir(), wantErr: "is a link"},
		{name: "other file", link: "AGENTS.md", target: "CLAUDE.md"},
		{name: "other file outside", link: "notes.txt", target: outside},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			base := t.TempDir()
			writeFiles(t, base, map[string]string{
				CompileCacheFile:   `{"paths": {"artifacts": "forge-artifacts", "build_infos": "artifacts/build-info", "libraries": ["lib"]}, "files": {"src/Linked.sol": {}, "other/Linked.sol": {}, "lib/dep/D.sol": {}, "notes-file": {}}}`,
				"CLAUDE.md":        "instructions",
				"other/Linked.sol": "contract Linked {}",
				"notes-file":       "notes",
				".env":             "KEY=secret",
			})
			if tt.link != "forge-artifacts" {
				writeFiles(t, base, map[string]string{"forge-artifacts/A.sol/A.json": `{"abi":[]}`})
			}
			require.NoError(t, os.MkdirAll(filepath.Dir(filepath.Join(base, tt.link)), 0o755))
			require.NoError(t, os.Symlink(tt.target, filepath.Join(base, tt.link)))

			var buf bytes.Buffer
			err := Write(&buf, base, nil, "")
			if tt.wantErr != "" {
				require.ErrorContains(t, err, tt.wantErr)
				return
			}
			require.NoError(t, err)
			files, _ := readArchive(t, buf.Bytes())
			require.NotContains(t, files, tt.link)
			for name, content := range files {
				require.NotContains(t, content, "secret", name)
			}
		})
	}
}

func TestWrite_LeavesOutEnvFiles(t *testing.T) {
	base := t.TempDir()
	writeFiles(t, base, map[string]string{
		CompileCacheFile:            testCompileCache,
		".env":                      "KEY=secret",
		".envrc":                    "export KEY=secret",
		"deploy-config/.env.local":  "KEY=secret",
		".envs/mainnet":             "KEY=secret",
		"deploy-config/devnet.json": "{}",
	})
	var buf bytes.Buffer
	require.NoError(t, Write(&buf, base, nil, ""))
	files, _ := readArchive(t, buf.Bytes())
	require.Contains(t, files, "deploy-config/devnet.json")
	for _, name := range []string{".env", ".envrc", "deploy-config/.env.local", ".envs/mainnet"} {
		require.NotContains(t, files, name)
	}
}

// TestWrite_ThroughLinkedProject checks that a project at a link packs.
func TestWrite_ThroughLinkedProject(t *testing.T) {
	base := t.TempDir()
	writeFiles(t, base, map[string]string{
		CompileCacheFile:               `{"paths": {"artifacts": "forge-artifacts", "libraries": ["lib"]}, "files": {"src/A.sol": {}}}`,
		"src/A.sol":                    "contract A {}",
		"forge-artifacts/A.sol/A.json": `{"abi":[]}`,
	})
	link := filepath.Join(t.TempDir(), "project")
	require.NoError(t, os.Symlink(base, link))

	var buf bytes.Buffer
	require.NoError(t, Write(&buf, link, nil, ""))
	files, _ := readArchive(t, buf.Bytes())
	require.Equal(t, "contract A {}", files["src/A.sol"])
}

// TestWrite_ForgeRunsBundleWithoutCompiling checks that forge runs a script of an unpacked bundle
// without compiling, also when the remappings that forge detects in a library depend on its files
// that are not sources of the build.
func TestWrite_ForgeRunsBundleWithoutCompiling(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()

	base := t.TempDir()
	writeFiles(t, base, map[string]string{
		"foundry.toml": "[profile.default]\nsrc = \"script\"\nremappings = [\"@dep/=lib/dep/contracts/\"]\n",
		"lib/dep/contracts/Dep.sol": `// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.13;

library Dep {
    function one() internal pure returns (uint256) {
        return 1;
    }
}
`,
		// Not a source of the build, but forge detects the remapping of the nested library from it.
		"lib/dep/lib/sub/src/Sub.sol": "// SPDX-License-Identifier: UNLICENSED\npragma solidity ^0.8.13;\n",
		"script/Dep.s.sol": `// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.13;

import {Dep} from "@dep/Dep.sol";

contract DepScript {
    function run(bytes memory) public pure returns (uint256) {
        return Dep.one();
    }
}
`,
	})
	build := forge.NewClient(forge.PathBinary())
	build.Wd = base
	build.Stdout = io.Discard
	build.Stderr = io.Discard
	require.NoError(t, build.Build(ctx))

	var buf bytes.Buffer
	require.NoError(t, Write(&buf, base, nil, ""))
	files, _ := readArchive(t, buf.Bytes())
	unpacked := t.TempDir()
	writeFiles(t, unpacked, files)

	cl := forge.NewClient(forge.PathBinary())
	cl.Wd = unpacked
	cl.Stdout = io.Discard
	cl.Stderr = io.Discard
	cl.FsPermissions = []forge.FsPermission{}
	_, _, err := cl.RunScript(ctx, "script/Dep.s.sol:DepScript", "run(bytes)", nil)
	require.NoError(t, err)
}

// TestWrite_ForgeRunsBundleOfBuildWithTests checks that forge runs a script of an unpacked bundle
// without compiling when the build compiled the tests too, and a test inherits from a contract that
// the script uses.
func TestWrite_ForgeRunsBundleOfBuildWithTests(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()

	base := t.TempDir()
	writeFiles(t, base, map[string]string{
		"foundry.toml": "[profile.default]\nsrc = \"src\"\ntest = \"test\"\nscript = \"script\"\n",
		"src/A.sol": `// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.13;

contract A {
    function one() public pure returns (uint256) {
        return 1;
    }
}
`,
		"test/A.t.sol": `// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.13;

import {A} from "src/A.sol";

contract AHarness is A {}

contract ATest {
    function test_one() public {
        require(new AHarness().one() == 1);
    }
}
`,
		"script/A.s.sol": `// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.13;

import {A} from "src/A.sol";

contract AScript {
    function run(bytes memory) public returns (uint256) {
        return new A().one();
    }
}
`,
	})
	build := forge.NewClient(forge.PathBinary())
	build.Wd = base
	build.Stdout = io.Discard
	build.Stderr = io.Discard
	require.NoError(t, build.Build(ctx))

	var buf bytes.Buffer
	require.NoError(t, Write(&buf, base, nil, ""))
	files, _ := readArchive(t, buf.Bytes())
	unpacked := t.TempDir()
	writeFiles(t, unpacked, files)

	cl := forge.NewClient(forge.PathBinary())
	cl.Wd = unpacked
	cl.Stdout = io.Discard
	cl.Stderr = io.Discard
	cl.FsPermissions = []forge.FsPermission{}
	_, _, err := cl.RunScript(ctx, "script/A.s.sol:AScript", "run(bytes)", nil)
	require.NoError(t, err)
}

// TestScriptReadDir_IsWhatScriptsMayRead ties ScriptReadDir to the directory that op-deployer lets
// scripts read.
func TestScriptReadDir_IsWhatScriptsMayRead(t *testing.T) {
	require.Equal(t, "./"+ScriptReadDir+"/", forge.ArtifactsReadPermission.Path)
}
