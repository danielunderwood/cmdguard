package cmdguard

import rego.v1

# Ask for sed -i (in-place edit)
rules["ask_sed_inplace"] := ask("sed -i modifies files in place") if {
	input.binary_name == "sed"
	input.parsed_flags.in_place
}

# A sed script can write files (`w`, `W`, `s///w`), run commands (`e`, `s///e`)
# and read other files (`r`, `R`), so being fed by a pipe does not make sed
# harmless. A piped sed is allowed only when cmdguard recognises everything on
# its command line: the options below, and scripts built from commands that do
# nothing but transform stdin to stdout. Anything else asks.
rules["allow_sed_in_pipe"] := allow("sed in a pipe (stdin -> stdout)") if {
	input.binary_name == "sed"
	input.prev_operator == "|"
	_sed_is_stdout_only
}

rules["ask_sed_in_pipe"] := ask("sed script not recognised as stdout-only - it may write files or run commands") if {
	input.binary_name == "sed"
	input.prev_operator == "|"
	not input.parsed_flags.in_place
	not _sed_is_stdout_only
}

# Every argument is checked, whichever of them sed would take as the script, so
# this does not depend on how the options were parsed.
_sed_is_stdout_only if {
	_sed_words_are_literal
	count(input.command) > 1
	every argument in array.slice(input.command, 1, count(input.command)) {
		_sed_argument_is_safe(argument)
	}
}

# The shell must pass sed the text cmdguard checks. Variables, substitutions,
# brace expansion and globs all change it, so every word has to be single-quoted,
# double-quoted without expansions (a `$` before a delimiter is literal), or made
# of characters the shell leaves alone.
_sed_words_are_literal if {
	single_quoted := `'[^']*'`
	double_quoted := "\"(?:[^$`\"\\\\]|\\$[/|]|\\\\[^$`\"\\\\\n])*\""
	bare := `[A-Za-z0-9_/.,:=@%+^-]+`
	word := sprintf(`(?:-[A-Za-z]*e|--expression=)?(?:%s|%s|%s)`, [single_quoted, double_quoted, bare])
	regex.match(sprintf(`^sed(?:[ \t]+%s)+[ \t]*$`, [word]), input.raw_command)
}

_sed_argument_is_safe(argument) if {
	regex.match(`^(?:-[nErsuz]+|-[nErsuz]*e|--(?:quiet|silent|regexp-extended|separate|unbuffered|null-data|expression))$`, argument)
}

_sed_argument_is_safe(argument) if {
	regex.match(sprintf(`^(?:-[nErsuz]*e|--expression=)?%s$`, [_sed_safe_script]), argument)
}

# A regex between delimiters. sed ignores a delimiter inside brackets, so this
# must never think a bracket expression closes earlier than sed does. Brackets
# are therefore recognised only without a bare delimiter, `[`, `]` or `^` in
# them, apart from a leading `^` and whole `[:class:]` items.
_sed_regex(d) := replace(`(?:[^D\\\[\n]|\\[^\n]|\[\^?(?:\[:[a-z]+:\]|[^D\[\]\\^\n]|\\[^\[\]\n])+\])*`, "D", d)

_sed_text(d) := replace(`(?:[^D\\\n]|\\[^\n])*`, "D", d)

# `s` with any flags except `w` and `e`, and `y`, for the usual delimiters.
_sed_substitutions := concat("|", [command |
	some d in ["/", "|", "#", ",", ":", "@"]
	command := sprintf(`s[%s]%s[%s]%s[%s][gpiImM0-9]*|y[%s]%s[%s]%s[%s]`, [
		d, _sed_regex(d), d, _sed_text(d), d,
		d, _sed_text(d), d, _sed_text(d), d,
	])
])

_sed_address := sprintf(`(?:[0-9]+(?:~[0-9]+)?|\$|/%s/[IM]*)`, [_sed_regex("/")])

_sed_addresses := sprintf(`(?:%s(?:[ \t]*,[ \t]*(?:%s|[+~][0-9]+))?[ \t]*(?:![ \t]*)?)?`, [_sed_address, _sed_address])

# Print, delete, hold-space, next, quit, label and branch commands.
_sed_command := sprintf(`(?:[=dDgGhHlnNpPxz]|[qQ][0-9]*|:[A-Za-z0-9_]+|[btT][ \t]*[A-Za-z0-9_]*|%s)`, [_sed_substitutions])

_sed_sequence(item) := sprintf(`[ \t\n;]*(?:%s(?:[ \t]*[\n;][ \t\n;]*%s)*)?[ \t\n;]*`, [item, item])

# One level of `{...}` is recognised; nested blocks ask.
_sed_safe_script := _sed_sequence(sprintf(`%s(?:%s|\{%s\})`, [
	_sed_addresses,
	_sed_command,
	_sed_sequence(concat("", [_sed_addresses, _sed_command])),
]))
