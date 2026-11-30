package cli

import "github.com/wincent/tasks/internal/config"

type launchOptions struct {
	model          string
	hasModel       bool
	terminalStatus bool
}

func loadUserConfig(streams IO) (config.Config, error) {
	home, _ := streams.userHomeDir()
	return config.Load(streams.getenv("XDG_CONFIG_HOME"), home)
}

func resolveLaunchOptions(a arguments, streams IO) (launchOptions, error) {
	cfg, err := loadUserConfig(streams)
	if err != nil {
		return launchOptions{}, err
	}
	terminalStatus, err := cfg.ResolveTerminalStatus(streams.getenv("TASKS_TERMINAL_STATUS"))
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
