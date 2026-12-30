package cmdguard

import rego.v1

# Ask for sed -i (in-place edit)
rules["ask_sed_inplace"] := ask("sed -i modifies files in place") if {
	input.binary_name == "sed"
	input.parsed_flags.in_place
}

# A sed script can write files (`w`, `W`, `s///w`), run commands (`e`, `s///e`)
# and read other files (`r`, `R`), so being fed by a pipe does not make sed
# harmless. `input.sed_analysis` reports whether cmdguard recognised every option
# and script as only transforming stdin to stdout. Anything else asks.
rules["allow_sed_in_pipe"] := allow("sed in a pipe (stdin -> stdout)") if {
	input.binary_name == "sed"
	input.prev_operator == "|"
	input.sed_analysis.is_stdout_only
}

rules["ask_sed_in_pipe"] := ask(sprintf("sed script not recognised as stdout-only: %s", [concern])) if {
	input.binary_name == "sed"
	input.prev_operator == "|"
	not input.parsed_flags.in_place
	not input.sed_analysis.is_stdout_only
	concern := object.get(input, ["sed_analysis", "concern"], "not analysed")
}
