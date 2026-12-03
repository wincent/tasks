package cli

import (
	"fmt"
	"path/filepath"

	"github.com/wincent/tasks/internal/config"
)

type launchOptions struct {
	model          string
	hasModel       bool
	terminalStatus bool
}

func loadUserConfig(streams IO) (config.Config, error) {
	xdg := streams.getenv("XDG_CONFIG_HOME")
	var home string
	if xdg == "" || !filepath.IsAbs(xdg) {
		if dir, err := streams.userHomeDir(); err == nil {
			home = dir
		}
	}
	return config.Load(xdg, home)
}

func resolveTerminalStatusConfig(cfg config.Config, streams IO) (bool, error) {
	terminalStatus, err := cfg.ResolveTerminalStatus(streams.getenv("TASKS_TERMINAL_STATUS"))
	if err != nil {
		return false, fmt.Errorf("TASKS_TERMINAL_STATUS: %w", err)
	}
	return terminalStatus, nil
}

func resolveTerminalStatus(streams IO) (bool, error) {
	cfg, err := loadUserConfig(streams)
	if err != nil {
		return false, err
	}
	return resolveTerminalStatusConfig(cfg, streams)
}

func resolveLaunchOptions(a arguments, streams IO) (launchOptions, error) {
	cfg, err := loadUserConfig(streams)
	if err != nil {
		return launchOptions{}, err
	}
	terminalStatus, err := resolveTerminalStatusConfig(cfg, streams)
	if err != nil {
		return launchOptions{}, err
	}
	opts := launchOptions{terminalStatus: terminalStatus}
	if len(a.values["--model"]) > 0 {
		opts.model = cfg.ResolveModel(a.value("--model"))
		opts.hasModel = true
	}
	return opts, nil
}
