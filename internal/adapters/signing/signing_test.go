package signing

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/testutil"
)

type runnerFunc func(context.Context, process.Command) process.Result

func (f runnerFunc) Run(ctx context.Context, c process.Command) process.Result { return f(ctx, c) }
func policy(format string) Policy {
	return Policy{Sign: true, Format: format, Programs: map[string]string{"openpgp": "gpg fixture with spaces", "x509": "gpgsm fixture", "ssh": "ssh fixture"}, MinimumTrust: 2}
}
func armor(format string) string {
	name := map[string]string{"openpgp": "PGP SIGNATURE", "x509": "SIGNED MESSAGE", "ssh": "SSH SIGNATURE"}[format]
	return "-----BEGIN " + name + "-----\nc2ln\n-----END " + name + "-----\n"
}

const payload = "tree 0000000000000000000000000000000000000000\ncommitter C <c@example.invalid> 1700000000 +0000\n\nmessage\n"

func TestSigningProtocolsAndFailureContracts(t *testing.T) {
	t.Parallel()
	for _, format := range []string{"openpgp", "x509", "ssh"} {
		for _, failure := range []string{"", "exit", "missing", "signal", "cancel", "empty", "malformed", "status"} {
			t.Run(format+"/"+failure, func(t *testing.T) {
				t.Parallel()
				ctx, cancel := context.WithCancel(context.Background())
				defer cancel()
				p := policy(format)
				p.HasKey = true
				p.Key = "key with spaces"
				called := 0
				var temp string
				a := Adapter{Directory: t.TempDir(), Environment: []string{"KEEP=exact"}, Runner: runnerFunc(func(ctx context.Context, c process.Command) process.Result {
					called++
					if c.Directory == "" || !reflect.DeepEqual(c.Environment, []string{"KEEP=exact"}) || !c.Group || c.Args[0] != p.Programs[format] {
						t.Fatalf("command: %+v", c)
					}
					if failure == "exit" {
						return process.Result{Code: 7}
					}
					if failure == "missing" {
						return process.Result{Code: 127, Err: os.ErrNotExist}
					}
					if failure == "signal" {
						return process.Result{Code: -15}
					}
					if failure == "cancel" {
						cancel()
					}
					result := armor(format)
					if failure == "empty" {
						result = ""
					}
					if failure == "malformed" {
						result = "not armor"
					}
					if format == "ssh" {
						temp = c.Args[len(c.Args)-1]
						data, err := os.ReadFile(temp)
						if err != nil || string(data) != payload {
							t.Fatalf("payload: %q %v", data, err)
						}
						if !reflect.DeepEqual(c.Args[1:8], []string{"-Y", "sign", "-n", "git", "-f", p.Key, "--"}) || len(c.Args) != 9 {
							t.Fatal(c.Args)
						}
						if err := os.WriteFile(temp+".sig", []byte(result), 0600); err != nil {
							t.Fatal(err)
						}
					} else {
						data, err := io.ReadAll(c.In)
						if err != nil || string(data) != payload {
							t.Fatalf("stdin: %q %v", data, err)
						}
						if !reflect.DeepEqual(c.Args[1:], []string{"--status-fd=2", "-bsau", p.Key}) {
							t.Fatal(c.Args)
						}
						fmt.Fprint(c.Out, result)
						if failure != "status" {
							fmt.Fprintln(c.Err, "[GNUPG:] SIG_CREATED D 1 10 00 1 FINGERPRINT")
						}
					}
					return process.Result{}
				})}
				signature, err := a.Sign(ctx, p, []byte(payload), git.Signature{})
				wantError := failure != "" && !(failure == "status" && format == "ssh")
				if (err != nil) != wantError || called != 1 {
					t.Fatalf("signature=%q err=%v calls=%d", signature, err, called)
				}
				if temp != "" {
					if _, err := os.Stat(filepath.Dir(temp)); !errors.Is(err, os.ErrNotExist) {
						t.Fatalf("temporary not removed: %v", err)
					}
				}
			})
		}
	}
}

func TestSigningKeyFallbackAndSSHDefaultCommand(t *testing.T) {
	t.Parallel()
	p := policy("openpgp")
	a := Adapter{Runner: runnerFunc(func(_ context.Context, c process.Command) process.Result {
		if c.Args[3] != "Committer <c@example.invalid>" {
			t.Fatal(c.Args)
		}
		fmt.Fprint(c.Out, armor("openpgp"))
		fmt.Fprintln(c.Err, "[GNUPG:] SIG_CREATED D")
		return process.Result{}
	})}
	if _, err := a.Sign(context.Background(), p, []byte(payload), git.Signature{Name: "Committer", Email: "c@example.invalid"}); err != nil {
		t.Fatal(err)
	}
	p = policy("ssh")
	p.DefaultKeyCommand = "'key program' \"a\\qb\" '$HOME;echo'"
	count := 0
	a.Runner = runnerFunc(func(_ context.Context, c process.Command) process.Result {
		count++
		if count == 1 {
			if !reflect.DeepEqual(c.Args, []string{"key program", "aqb", "$HOME;echo"}) {
				t.Fatal(c.Args)
			}
			fmt.Fprintln(c.Out, "key::ssh-ed25519 AAAA fixture")
			fmt.Fprintln(c.Out, "ignored")
			return process.Result{}
		}
		if len(c.Args) < 3 || c.Args[len(c.Args)-3] != "-U" || c.Args[len(c.Args)-2] != "--" {
			t.Fatal(c.Args)
		}
		key, err := os.ReadFile(c.Args[6])
		if err != nil || string(key) != "ssh-ed25519 AAAA fixture" {
			t.Fatalf("%q %v", key, err)
		}
		if err := os.WriteFile(c.Args[len(c.Args)-1]+".sig", []byte(armor("ssh")), 0600); err != nil {
			t.Fatal(err)
		}
		return process.Result{}
	})
	if _, err := a.Sign(context.Background(), p, []byte(payload), git.Signature{}); err != nil {
		t.Fatal(err)
	}
	for _, bad := range []string{"", "'bad", "trailing\\", " leading"} {
		if _, err := splitCommand(bad); err == nil {
			t.Fatalf("accepted %q", bad)
		}
	}
}

func sshArmorWithExactSize(t *testing.T, totalBytes int) []byte {
	t.Helper()
	const (
		header = "-----BEGIN SSH SIGNATURE-----\n"
		footer = "-----END SSH SIGNATURE-----\n"
	)
	bodyLen := totalBytes - len(header) - len(footer)
	if bodyLen < 5 {
		t.Fatalf("totalBytes too small: %d", totalBytes)
	}
	// Trailing newline before footer plus 0-3 extra newlines so base64 data length is a multiple of 4.
	newlines := 1 + (bodyLen-1)%4
	encodedLen := bodyLen - newlines
	var b strings.Builder
	b.Grow(totalBytes)
	b.WriteString(header)
	b.WriteString(strings.Repeat("A", encodedLen))
	b.WriteString(strings.Repeat("\n", newlines))
	b.WriteString(footer)
	if b.Len() != totalBytes {
		t.Fatalf("built armor len = %d, want %d", b.Len(), totalBytes)
	}
	return []byte(b.String())
}

func TestSSHSignRejectsNonRegularAndOversizedSignatureFiles(t *testing.T) {
	t.Parallel()
	secretDir := t.TempDir()
	secretSig := filepath.Join(secretDir, "secret.sig")
	if err := os.WriteFile(secretSig, []byte(armor("ssh")), 0600); err != nil {
		t.Fatal(err)
	}

	for _, tc := range []struct {
		name    string
		prepare func(t *testing.T, sigPath string)
		wantErr error
	}{
		{
			name: "symlink",
			prepare: func(t *testing.T, sigPath string) {
				if err := os.Symlink(secretSig, sigPath); err != nil {
					t.Fatal(err)
				}
			},
			wantErr: state.ErrNotRegularFile,
		},
		{
			name: "dangling-symlink",
			prepare: func(t *testing.T, sigPath string) {
				if err := os.Symlink(filepath.Join(secretDir, "missing.sig"), sigPath); err != nil {
					t.Fatal(err)
				}
			},
			wantErr: state.ErrNotRegularFile,
		},
		{
			name: "fifo",
			prepare: func(t *testing.T, sigPath string) {
				if err := syscall.Mkfifo(sigPath, 0600); err != nil {
					t.Fatal(err)
				}
			},
			wantErr: state.ErrNotRegularFile,
		},
		{
			name: "directory",
			prepare: func(t *testing.T, sigPath string) {
				if err := os.Mkdir(sigPath, 0700); err != nil {
					t.Fatal(err)
				}
			},
			wantErr: state.ErrNotRegularFile,
		},
		{
			name: "oversized-sparse",
			prepare: func(t *testing.T, sigPath string) {
				f, err := os.Create(sigPath)
				if err != nil {
					t.Fatal(err)
				}
				if err := f.Truncate(maxSSHSignatureBytes + 1); err != nil {
					f.Close()
					t.Fatal(err)
				}
				if err := f.Close(); err != nil {
					t.Fatal(err)
				}
			},
			wantErr: state.ErrFileTooLarge,
		},
		{
			name: "oversized-valid-armor",
			prepare: func(t *testing.T, sigPath string) {
				if err := os.WriteFile(sigPath, sshArmorWithExactSize(t, maxSSHSignatureBytes+1), 0600); err != nil {
					t.Fatal(err)
				}
			},
			wantErr: state.ErrFileTooLarge,
		},
		{
			name: "exact-limit-valid-armor",
			prepare: func(t *testing.T, sigPath string) {
				if err := os.WriteFile(sigPath, sshArmorWithExactSize(t, maxSSHSignatureBytes), 0600); err != nil {
					t.Fatal(err)
				}
			},
			wantErr: nil,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			p := policy("ssh")
			p.HasKey = true
			p.Key = "key::ssh-ed25519 AAAA fixture"
			var temp string
			a := Adapter{
				Directory: t.TempDir(),
				Runner: runnerFunc(func(_ context.Context, c process.Command) process.Result {
					temp = c.Args[len(c.Args)-1]
					tc.prepare(t, temp+".sig")
					return process.Result{}
				}),
			}
			sig, err := a.Sign(context.Background(), p, []byte(payload), git.Signature{})
			if tc.wantErr == nil {
				if err != nil || len(sig) != maxSSHSignatureBytes {
					t.Fatalf("Sign(%s) = len %d, err %v; want exact-limit signature", tc.name, len(sig), err)
				}
			} else {
				if !errors.Is(err, tc.wantErr) {
					t.Fatalf("Sign(%s) err = %v; want %v", tc.name, err, tc.wantErr)
				}
				if tc.name == "dangling-symlink" && errors.Is(err, os.ErrNotExist) {
					t.Fatalf("Sign(%s) err = %v; must not report os.ErrNotExist", tc.name, err)
				}
				if sig != nil {
					t.Fatalf("Sign(%s) returned unexpected signature bytes", tc.name)
				}
			}
			if temp == "" {
				t.Fatal("expected ssh-keygen runner to be invoked")
			}
			if _, statErr := os.Stat(filepath.Dir(temp)); !errors.Is(statErr, os.ErrNotExist) {
				t.Fatalf("temporary directory not removed: %v", statErr)
			}
		})
	}
}

func TestMergeVerificationGPGAndX509TrustStatuses(t *testing.T) {
	t.Parallel()
	type verifyCase struct {
		format, status, level string
	}
	cases := make([]verifyCase, 0, 8*len(trustNames)+4)
	for _, status := range []string{"GOODSIG", "BADSIG", "ERRSIG", "EXPSIG", "EXPKEYSIG", "REVKEYSIG", "absent", "duplicate"} {
		for _, level := range trustNames {
			cases = append(cases, verifyCase{"openpgp", status, level})
		}
	}
	// OpenPGP and X.509 share status/trust parsing; cover X.509 dispatch and
	// representative outcomes without duplicating the full 40-case matrix.
	cases = append(cases,
		verifyCase{"x509", "GOODSIG", "marginal"},
		verifyCase{"x509", "GOODSIG", "never"},
		verifyCase{"x509", "BADSIG", "ultimate"},
		verifyCase{"x509", "duplicate", "ultimate"},
	)
	for _, tc := range cases {
		t.Run(tc.format+"/"+tc.status+"/"+tc.level, func(t *testing.T) {
			t.Parallel()
			p := policy(tc.format)
			a := Adapter{Runner: runnerFunc(func(_ context.Context, c process.Command) process.Result {
				wantPrefix := []string{p.Programs[tc.format], "--status-fd=1", "--verify", "--"}
				if tc.format == "openpgp" {
					wantPrefix = []string{p.Programs[tc.format], "--keyid-format=long", "--status-fd=1", "--verify", "--"}
				}
				if len(c.Args) != len(wantPrefix)+2 || !reflect.DeepEqual(c.Args[:len(wantPrefix)], wantPrefix) || c.Args[len(c.Args)-1] != "-" {
					t.Fatalf("unexpected verify args for %s: %q", tc.format, c.Args)
				}
				data, err := io.ReadAll(c.In)
				if err != nil || string(data) != payload {
					t.Fatalf("payload %q %v", data, err)
				}
				switch tc.status {
				case "absent":
				case "duplicate":
					fmt.Fprintln(c.Out, "[GNUPG:] GOODSIG KEY User\n[GNUPG:] GOODSIG KEY User")
				default:
					fmt.Fprintf(c.Out, "[GNUPG:] %s KEY User\n", tc.status)
				}
				fmt.Fprintln(c.Out, "[GNUPG:] VALIDSIG FINGERPRINT 2023-11-14 1700000000 0 4 0 22 8 00 FINGERPRINT")
				fmt.Fprintf(c.Out, "[GNUPG:] TRUST_%s\n", strings.ToUpper(tc.level))
				return process.Result{}
			})}
			err := a.VerifyMerge(context.Background(), p, []byte(payload), []byte(armor(tc.format)))
			rank, _ := trust(tc.level)
			if (err == nil) != (tc.status == "GOODSIG" && rank >= p.MinimumTrust) {
				t.Fatalf("err=%v", err)
			}
			p.MinimumTrust = 0
			err = a.VerifyMerge(context.Background(), p, []byte(payload), []byte(armor(tc.format)))
			if (err == nil) != (tc.status == "GOODSIG") {
				t.Fatalf("configured minimum: %v", err)
			}
		})
	}
}

func TestMergeVerificationValidSigAndDuplicateTrustRegression(t *testing.T) {
	t.Parallel()
	const (
		goodSig  = "[GNUPG:] GOODSIG KEY User\n"
		validSig = "[GNUPG:] VALIDSIG FINGERPRINT 2023-11-14 1700000000 0 4 0 22 8 00 FINGERPRINT\n"
	)
	for _, format := range []string{"openpgp", "x509"} {
		for _, tc := range []struct {
			name        string
			output      string
			wantDefault bool
			wantMinZero bool
		}{
			{
				name:        "valid-single",
				output:      goodSig + validSig + "[GNUPG:] TRUST_FULLY\n",
				wantDefault: true,
				wantMinZero: true,
			},
			{
				name:        "missing-validsig",
				output:      goodSig + "[GNUPG:] TRUST_ULTIMATE\n",
				wantDefault: false,
				wantMinZero: false,
			},
			{
				name:        "validsig-without-space",
				output:      goodSig + "[GNUPG:] VALIDSIG\n[GNUPG:] TRUST_ULTIMATE\n",
				wantDefault: false,
				wantMinZero: false,
			},
			{
				name:        "duplicate-validsig",
				output:      goodSig + validSig + validSig + "[GNUPG:] TRUST_ULTIMATE\n",
				wantDefault: false,
				wantMinZero: false,
			},
			{
				name:        "validsig-without-goodsig",
				output:      validSig + "[GNUPG:] TRUST_ULTIMATE\n",
				wantDefault: false,
				wantMinZero: false,
			},
			{
				name:        "duplicate-trust-upgrade",
				output:      goodSig + validSig + "[GNUPG:] TRUST_NEVER\n[GNUPG:] TRUST_ULTIMATE\n",
				wantDefault: false,
				wantMinZero: false,
			},
			{
				name:        "duplicate-trust-downgrade",
				output:      goodSig + validSig + "[GNUPG:] TRUST_ULTIMATE\n[GNUPG:] TRUST_NEVER\n",
				wantDefault: false,
				wantMinZero: false,
			},
			{
				name:        "duplicate-trust-identical",
				output:      goodSig + validSig + "[GNUPG:] TRUST_ULTIMATE\n[GNUPG:] TRUST_ULTIMATE\n",
				wantDefault: false,
				wantMinZero: false,
			},
			{
				name:        "duplicate-trust-undefined",
				output:      goodSig + validSig + "[GNUPG:] TRUST_UNDEFINED\n[GNUPG:] TRUST_UNDEFINED\n",
				wantDefault: false,
				wantMinZero: false,
			},
			{
				name:        "missing-trust",
				output:      goodSig + validSig,
				wantDefault: false,
				wantMinZero: true,
			},
		} {
			t.Run(format+"/"+tc.name, func(t *testing.T) {
				t.Parallel()
				p := policy(format)
				a := Adapter{Runner: runnerFunc(func(_ context.Context, c process.Command) process.Result {
					fmt.Fprint(c.Out, tc.output)
					return process.Result{}
				})}
				err := a.VerifyMerge(context.Background(), p, []byte(payload), []byte(armor(format)))
				if (err == nil) != tc.wantDefault {
					t.Fatalf("default min trust: err=%v, wantOK=%v", err, tc.wantDefault)
				}
				p.MinimumTrust = 0
				err = a.VerifyMerge(context.Background(), p, []byte(payload), []byte(armor(format)))
				if (err == nil) != tc.wantMinZero {
					t.Fatalf("min trust 0: err=%v, wantOK=%v", err, tc.wantMinZero)
				}
			})
		}
	}
}

func TestTemporaryNormalizesLeadingDashTMPDIR(t *testing.T) {
	base := t.TempDir()
	dashDir := filepath.Join(base, "-tmpdir")
	if err := os.Mkdir(dashDir, 0700); err != nil {
		t.Fatal(err)
	}
	t.Chdir(base)
	t.Setenv("TMPDIR", "-tmpdir")

	wd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	wantParent := filepath.Join(wd, "-tmpdir")

	dir, err := temporary()
	if err != nil {
		t.Fatalf("temporary() failed: %v", err)
	}
	defer os.RemoveAll(dir)
	if !filepath.IsAbs(dir) || strings.HasPrefix(dir, "-") {
		t.Fatalf("temporary() = %q; want absolute non-dash path", dir)
	}
	if filepath.Dir(dir) != wantParent {
		t.Fatalf("filepath.Dir(%q) = %q; want %q", dir, filepath.Dir(dir), wantParent)
	}

	assertSafeTempPath := func(t *testing.T, path string) {
		t.Helper()
		if !filepath.IsAbs(path) || strings.HasPrefix(path, "-") {
			t.Fatalf("temp path %q must be absolute and not start with '-'", path)
		}
		if filepath.Dir(filepath.Dir(path)) != wantParent {
			t.Fatalf("temp path %q parent dir = %q; want %q", path, filepath.Dir(filepath.Dir(path)), wantParent)
		}
	}

	t.Run("ssh-sign-file-key", func(t *testing.T) {
		p := policy("ssh")
		p.HasKey = true
		p.Key = "id_ed25519"
		var payloadPath string
		a := Adapter{Directory: base, Runner: runnerFunc(func(_ context.Context, c process.Command) process.Result {
			if len(c.Args) != 9 || !reflect.DeepEqual(c.Args[:8], []string{p.Programs["ssh"], "-Y", "sign", "-n", "git", "-f", p.Key, "--"}) {
				t.Fatalf("unexpected ssh sign args: %q", c.Args)
			}
			payloadPath = c.Args[8]
			assertSafeTempPath(t, payloadPath)
			if err := os.WriteFile(payloadPath+".sig", []byte(armor("ssh")), 0600); err != nil {
				t.Fatal(err)
			}
			return process.Result{}
		})}
		if _, err := a.Sign(context.Background(), p, []byte(payload), git.Signature{}); err != nil {
			t.Fatalf("Sign failed: %v", err)
		}
		if _, err := os.Stat(filepath.Dir(payloadPath)); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("temp dir not removed: %v", err)
		}
	})

	t.Run("ssh-sign-literal-key", func(t *testing.T) {
		p := policy("ssh")
		p.HasKey = true
		p.Key = "key::ssh-ed25519 AAAA fixture"
		var payloadPath string
		a := Adapter{Directory: base, Runner: runnerFunc(func(_ context.Context, c process.Command) process.Result {
			if len(c.Args) != 10 || !reflect.DeepEqual(c.Args[:6], []string{p.Programs["ssh"], "-Y", "sign", "-n", "git", "-f"}) || !reflect.DeepEqual(c.Args[7:9], []string{"-U", "--"}) {
				t.Fatalf("unexpected ssh literal sign args: %q", c.Args)
			}
			assertSafeTempPath(t, c.Args[6])
			payloadPath = c.Args[9]
			assertSafeTempPath(t, payloadPath)
			if err := os.WriteFile(payloadPath+".sig", []byte(armor("ssh")), 0600); err != nil {
				t.Fatal(err)
			}
			return process.Result{}
		})}
		if _, err := a.Sign(context.Background(), p, []byte(payload), git.Signature{}); err != nil {
			t.Fatalf("Sign failed: %v", err)
		}
		if _, err := os.Stat(filepath.Dir(payloadPath)); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("temp dir not removed: %v", err)
		}
	})

	for _, format := range []string{"openpgp", "x509"} {
		t.Run("verify-"+format, func(t *testing.T) {
			p := policy(format)
			var sigPath string
			a := Adapter{Directory: base, Runner: runnerFunc(func(_ context.Context, c process.Command) process.Result {
				wantPrefix := []string{p.Programs[format], "--status-fd=1", "--verify", "--"}
				if format == "openpgp" {
					wantPrefix = []string{p.Programs[format], "--keyid-format=long", "--status-fd=1", "--verify", "--"}
				}
				if len(c.Args) != len(wantPrefix)+2 || !reflect.DeepEqual(c.Args[:len(wantPrefix)], wantPrefix) || c.Args[len(c.Args)-1] != "-" {
					t.Fatalf("unexpected verify args: %q", c.Args)
				}
				sigPath = c.Args[len(wantPrefix)]
				assertSafeTempPath(t, sigPath)
				fmt.Fprintln(c.Out, "[GNUPG:] GOODSIG KEY User")
				fmt.Fprintln(c.Out, "[GNUPG:] VALIDSIG FINGERPRINT 2023-11-14 1700000000 0 4 0 22 8 00 FINGERPRINT")
				fmt.Fprintln(c.Out, "[GNUPG:] TRUST_FULLY")
				return process.Result{}
			})}
			if err := a.VerifyMerge(context.Background(), p, []byte(payload), []byte(armor(format))); err != nil {
				t.Fatalf("VerifyMerge(%s) failed: %v", format, err)
			}
			if _, err := os.Stat(filepath.Dir(sigPath)); !errors.Is(err, os.ErrNotExist) {
				t.Fatalf("temp dir not removed: %v", err)
			}
		})
	}

	t.Run("verify-ssh", func(t *testing.T) {
		p := policy("ssh")
		p.AllowedSigners = "allowed"
		var sigPath string
		a := Adapter{Directory: base, Runner: runnerFunc(func(_ context.Context, c process.Command) process.Result {
			switch c.Args[2] {
			case "find-principals":
				sigPath = c.Args[6]
				assertSafeTempPath(t, sigPath)
				fmt.Fprintln(c.Out, "signer@example.invalid")
			case "verify":
				assertSafeTempPath(t, c.Args[10])
				fmt.Fprintln(c.Out, "Good \"git\" signature for signer@example.invalid with ED25519 key SHA256:fixture")
			default:
				t.Fatalf("unexpected ssh verify command: %q", c.Args)
			}
			return process.Result{}
		})}
		if err := a.VerifyMerge(context.Background(), p, []byte(payload), []byte(armor("ssh"))); err != nil {
			t.Fatalf("VerifyMerge(ssh) failed: %v", err)
		}
		if _, err := os.Stat(filepath.Dir(sigPath)); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("temp dir not removed: %v", err)
		}
	})
}

func TestSSHVerificationPrincipalsTimeRevocationAndTrust(t *testing.T) {
	t.Parallel()
	for _, mode := range []string{"good", "bad", "unknown", "revoked", "expired", "ultimate", "missing-revocation", "malformed", "cancel"} {
		t.Run(mode, func(t *testing.T) {
			t.Parallel()
			p := policy("ssh")
			p.AllowedSigners = "allowed signers"
			p.Revocation = "revoked"
			root := t.TempDir()
			if mode != "missing-revocation" {
				if err := os.WriteFile(filepath.Join(root, p.Revocation), nil, 0600); err != nil {
					t.Fatal(err)
				}
			}
			if mode == "ultimate" {
				p.MinimumTrust = 4
			}
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			count := 0
			var diagnostic strings.Builder
			a := Adapter{Directory: root, Diagnostic: &diagnostic, Runner: runnerFunc(func(_ context.Context, c process.Command) process.Result {
				count++
				if !strings.Contains(strings.Join(c.Args, " "), "-Overify-time=") {
					t.Fatal(c.Args)
				}
				if c.Args[2] == "find-principals" {
					if mode == "cancel" {
						cancel()
					}
					if mode != "unknown" && mode != "expired" {
						fmt.Fprintln(c.Out, "first\r\nsecond")
					}
					return process.Result{}
				}
				if c.Args[2] == "check-novalidate" {
					return process.Result{}
				}
				revoked := strings.Contains(strings.Join(c.Args, " "), " -r revoked")
				if revoked != (mode != "missing-revocation") {
					t.Fatal(c.Args)
				}
				if mode == "bad" || mode == "revoked" || count == 2 {
					return process.Result{Code: 1}
				}
				if mode == "malformed" {
					fmt.Fprintln(c.Out, "Good but not a signature")
				} else {
					fmt.Fprintln(c.Out, "Good \"git\" signature for second with ED25519 key SHA256:fixture")
				}
				return process.Result{}
			})}
			err := a.VerifyMerge(ctx, p, []byte(payload), []byte(armor("ssh")))
			if (err == nil) != (mode == "good" || mode == "missing-revocation") {
				t.Fatalf("error=%v", err)
			}
			if mode == "missing-revocation" && !strings.Contains(diagnostic.String(), "not found") {
				t.Fatal("missing warning")
			}
		})
	}
}

func TestSSHVerificationMissingRevocationSanitizesTTYDiagnostic(t *testing.T) {
	t.Parallel()
	runner := runnerFunc(func(_ context.Context, c process.Command) process.Result {
		switch c.Args[2] {
		case "find-principals":
			fmt.Fprintln(c.Out, "signer@example.invalid")
		case "verify":
			fmt.Fprintln(c.Out, "Good \"git\" signature for signer@example.invalid with ED25519 key SHA256:fixture")
		default:
			t.Fatalf("unexpected ssh-keygen operation: %q", c.Args)
		}
		return process.Result{}
	})

	for _, tc := range []struct {
		name       string
		revocation string
		wantTTY    string
	}{
		{
			name:       "strips ansi osc dcs c1 and cr",
			revocation: "missing-\x1b[31mred\x1b[0m-\x1b]52;c;ZGF0YQ==\x07\x1bPtmux;\x1b\x1b]0;t\x07\x1b\\\u009b32mgreen\u009b0m\u009d0;evil\u009c\rfile",
			wantTTY:    "warning: ssh signing revocation file configured but not found: missing-red-greenfile\n",
		},
		{
			name:       "unterminated osc keeps trailing newline",
			revocation: "missing\x1b]0;unterminated",
			wantTTY:    "warning: ssh signing revocation file configured but not found: missing\n",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			p := policy("ssh")
			p.AllowedSigners = "allowed"
			p.Revocation = tc.revocation
			root := t.TempDir()

			tty, readTTY := testutil.CapturePTY(t, 120)
			a := Adapter{Directory: root, Diagnostic: tty, Runner: runner}
			if err := a.VerifyMerge(context.Background(), p, []byte(payload), []byte(armor("ssh"))); err != nil {
				t.Fatalf("VerifyMerge(tty): %v", err)
			}
			if got := readTTY(); got != tc.wantTTY {
				t.Fatalf("tty diagnostic = %q; want %q", got, tc.wantTTY)
			}

			var buf bytes.Buffer
			a.Diagnostic = &buf
			if err := a.VerifyMerge(context.Background(), p, []byte(payload), []byte(armor("ssh"))); err != nil {
				t.Fatalf("VerifyMerge(buffer): %v", err)
			}
			wantRaw := fmt.Sprintf("warning: ssh signing revocation file configured but not found: %s\n", tc.revocation)
			if buf.String() != wantRaw {
				t.Fatalf("non-tty diagnostic = %q; want %q", buf.String(), wantRaw)
			}
		})
	}
}

func TestSSHVerificationEpochZeroOmitsVerifyTimeArg(t *testing.T) {
	t.Parallel()
	const epochZeroPayload = "tree 0000000000000000000000000000000000000000\ncommitter C <c@example.invalid> 0 +0000\n\nmessage\n"

	for _, tc := range []struct {
		name      string
		principal string
		revoked   bool
		wantErr   bool
	}{
		{name: "valid-with-revocation-file", principal: "signer@example.invalid", revoked: false, wantErr: false},
		{name: "revoked-with-revocation-file", principal: "signer@example.invalid", revoked: true, wantErr: true},
		{name: "unknown-principal-check-novalidate", principal: "", revoked: false, wantErr: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			root := t.TempDir()
			p := policy("ssh")
			p.AllowedSigners = "allowed signers"
			p.Revocation = "revoked"
			if err := os.WriteFile(filepath.Join(root, p.Revocation), nil, 0600); err != nil {
				t.Fatal(err)
			}

			var calls [][]string
			a := Adapter{Directory: root, Runner: runnerFunc(func(_ context.Context, c process.Command) process.Result {
				args := append([]string(nil), c.Args...)
				calls = append(calls, args)
				for _, arg := range args {
					if arg == "" || strings.HasPrefix(arg, "-Overify-time=") {
						t.Fatalf("unexpected empty or verify-time arg in %q", args)
					}
				}
				switch args[2] {
				case "find-principals":
					if tc.principal != "" {
						fmt.Fprintln(c.Out, tc.principal)
					}
					return process.Result{}
				case "check-novalidate":
					return process.Result{}
				case "verify":
					// Simulate POSIX getopt: stop option parsing at the first non-option argument.
					hasRevocation := false
					for i := 1; i < len(args); i++ {
						if !strings.HasPrefix(args[i], "-") || args[i] == "-" {
							break
						}
						switch args[i] {
						case "-Y", "-n", "-f", "-I", "-s", "-O":
							i++
						case "-r":
							if i+1 < len(args) && args[i+1] == p.Revocation {
								hasRevocation = true
							}
							i++
						}
					}
					if !hasRevocation {
						t.Fatalf("verify did not receive parseable -r %q before non-option args: %q", p.Revocation, args)
					}
					if tc.revoked {
						return process.Result{Code: 1}
					}
					fmt.Fprintf(c.Out, "Good \"git\" signature for %s with ED25519 key SHA256:fixture\n", tc.principal)
					return process.Result{}
				default:
					t.Fatalf("unexpected ssh-keygen operation: %q", args)
					return process.Result{Code: 1}
				}
			})}

			err := a.VerifyMerge(context.Background(), p, []byte(epochZeroPayload), []byte(armor("ssh")))
			if (err != nil) != tc.wantErr {
				t.Fatalf("VerifyMerge err=%v, wantErr=%v", err, tc.wantErr)
			}
			if len(calls) != 2 {
				t.Fatalf("expected 2 ssh-keygen invocations, got %d: %q", len(calls), calls)
			}
			sigPath := calls[0][6]
			wantFind := []string{p.Programs["ssh"], "-Y", "find-principals", "-f", p.AllowedSigners, "-s", sigPath}
			if !reflect.DeepEqual(calls[0], wantFind) {
				t.Fatalf("find-principals argv = %q, want %q", calls[0], wantFind)
			}
			if tc.principal == "" {
				wantCheck := []string{p.Programs["ssh"], "-Y", "check-novalidate", "-n", "git", "-s", sigPath}
				if !reflect.DeepEqual(calls[1], wantCheck) {
					t.Fatalf("check-novalidate argv = %q, want %q", calls[1], wantCheck)
				}
			} else {
				wantVerify := []string{p.Programs["ssh"], "-Y", "verify", "-n", "git", "-f", p.AllowedSigners, "-I", tc.principal, "-s", sigPath, "-r", p.Revocation}
				if !reflect.DeepEqual(calls[1], wantVerify) {
					t.Fatalf("verify argv = %q, want %q", calls[1], wantVerify)
				}
			}
		})
	}
}

func loadPolicy(repo *git.Repository) (Policy, error) {
	entries, err := repo.ConfigurationEntries()
	if err != nil {
		return Policy{}, err
	}
	return ParsePolicy(entries)
}

func TestSigningPolicyFileFreshnessAndFrozenCommandIncludes(t *testing.T) {
	root := t.TempDir()
	local := filepath.Join(root, "local.config")
	command := filepath.Join(root, "command.config")
	if err := os.WriteFile(local, []byte("[gpg]\nprogram = original\n"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(command, []byte("[user]\nsigningKey = frozen\n"), 0600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("GIT_CONFIG_COUNT", "1")
	t.Setenv("GIT_CONFIG_KEY_0", "include.path")
	t.Setenv("GIT_CONFIG_VALUE_0", command)
	repo, err := git.Init(filepath.Join(root, "repo"), "", false)
	if err != nil {
		t.Fatal(err)
	}
	defer repo.Close()
	if err := repo.SetLocalConfig("commit.gpgsign", "true"); err != nil {
		t.Fatal(err)
	}
	if err := repo.SetLocalConfig("include.path", local); err != nil {
		t.Fatal(err)
	}
	p, err := loadPolicy(repo)
	if err != nil || p.Key != "frozen" || p.Programs["openpgp"] != "original" {
		t.Fatalf("%+v %v", p, err)
	}
	if err := os.WriteFile(local, []byte("[gpg]\nprogram = updated\n"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(command, []byte("[user]\nsigningKey = changed\n"), 0600); err != nil {
		t.Fatal(err)
	}
	p, err = loadPolicy(repo)
	if err != nil || p.Key != "frozen" || p.Programs["openpgp"] != "updated" {
		t.Fatalf("%+v %v", p, err)
	}
}

func TestSigningPolicySnapshotBooleanAssignments(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name     string
		entry    git.ConfigurationEntry
		wantSign bool
	}{
		{"implicit", git.ConfigurationEntry{Name: "commit.gpgsign"}, true},
		{"true", git.ConfigurationEntry{Name: "commit.gpgsign", Value: "true", HasValue: true}, true},
		{"false", git.ConfigurationEntry{Name: "commit.gpgsign", Value: "false", HasValue: true}, false},
		{"zero", git.ConfigurationEntry{Name: "commit.gpgsign", Value: "0", HasValue: true}, false},
		{"negative", git.ConfigurationEntry{Name: "commit.gpgsign", Value: "-2", HasValue: true}, true},
		{"empty", git.ConfigurationEntry{Name: "commit.gpgsign", Value: "", HasValue: true}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			p, err := ParsePolicy([]git.ConfigurationEntry{
				tc.entry,
				{Name: "merge.verifysignatures", Value: "false", HasValue: true},
			})
			if err != nil || p.Sign != tc.wantSign || p.Verify {
				t.Fatalf("policy=%+v err=%v", p, err)
			}
		})
	}
	t.Run("shadowed-invalid", func(t *testing.T) {
		t.Parallel()
		// Like Git's merge callback, reject even an overridden invalid entry.
		if _, err := ParsePolicy([]git.ConfigurationEntry{
			{Name: "commit.gpgsign", Value: "invalid", HasValue: true},
			{Name: "commit.gpgsign", Value: "false", HasValue: true},
		}); err == nil {
			t.Fatal("accepted shadowed invalid boolean")
		}
	})
}

func TestSigningPolicyOrderedAliasesAndInvalidSettings(t *testing.T) {
	t.Parallel()
	entry := func(name, value string) git.ConfigurationEntry {
		return git.ConfigurationEntry{Name: name, Value: value, HasValue: true}
	}
	base := []git.ConfigurationEntry{
		entry("commit.gpgsign", "true"),
		entry("gpg.program", "legacy"),
		entry("gpg.openpgp.program", "modern"),
		entry("gpg.format", "x509"),
		entry("gpg.x509.program", "x509 program"),
		entry("gpg.mintrustlevel", "ULTIMATE"),
		entry("user.signingkey", "identity"),
	}
	p, err := ParsePolicy(base)
	if err != nil || p.Programs["openpgp"] != "modern" || p.Programs["x509"] != "x509 program" || p.Format != "x509" || p.MinimumTrust != 4 || p.Key != "identity" {
		t.Fatalf("%+v %v", p, err)
	}
	// A later legacy alias must override the earlier format alias.
	p, err = ParsePolicy(append(append([]git.ConfigurationEntry(nil), base...), entry("gpg.program", "later")))
	if err != nil || p.Programs["openpgp"] != "later" {
		t.Fatalf("%+v %v", p, err)
	}
	for _, tc := range []struct {
		name    string
		entries []git.ConfigurationEntry
	}{
		{"invalid-commit-gpgsign", []git.ConfigurationEntry{entry("commit.gpgsign", "invalid")}},
		{"invalid-merge-verifysignatures", []git.ConfigurationEntry{entry("merge.verifysignatures", "invalid")}},
		{"invalid-gpg-format", []git.ConfigurationEntry{entry("commit.gpgsign", "true"), entry("gpg.format", "unknown")}},
		{"invalid-gpg-mintrustlevel", []git.ConfigurationEntry{entry("commit.gpgsign", "true"), entry("gpg.mintrustlevel", "unknown")}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			if _, err := ParsePolicy(tc.entries); err == nil {
				t.Fatalf("accepted %v", tc.entries)
			}
		})
	}
}
