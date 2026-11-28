package cli

func init() {
	commands.register(commandSpec{
		name: "close", autoCorrect: usesBodyEditor, min: 1, max: 1, numbered: true, options: bodyOptions(),
		usage:   "NUMBER " + bodyUsage,
		summary: "Close a task with a note, without merging or discarding work.",
		details: bodyHelp,
		run:     withTaskStore(storeRequirements{mutation: true, taskLock: true, body: true}, addNote),
	})
}
