//! Shell completion scripts, printed by `inputoutput --completions SHELL`
//! (as `gh`, `rustup` and others do). They complete the options, the model
//! names for `-m` (asked from `inputoutput --model-names`, so they follow
//! the config), saved conversations for `--resume` and paths after `@`
//! in a question. Each covers the short name `io` too.

use crate::cli::Shell;

pub fn script(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash => BASH,
        Shell::Zsh => ZSH,
        Shell::Fish => FISH,
    }
}

const BASH: &str = r#"# bash completion for inputoutput (and its short name io)
# Load it with: eval "$(inputoutput --completions bash)"

_inputoutput() {
    local cur=${COMP_WORDS[COMP_CWORD]}
    local prev=${COMP_WORDS[COMP_CWORD-1]}
    local IFS=$'\n'
    COMPREPLY=()
    case $prev in
        -m|--model)
            local name
            for name in $(compgen -W "$(command inputoutput --model-names 2>/dev/null)" -- "$cur"); do
                COMPREPLY+=("$(printf '%q' "$name")")
            done
            return ;;
        --resume)
            compopt -o filenames 2>/dev/null
            COMPREPLY=($(compgen -f -- "$cur"))
            return ;;
        --completions)
            COMPREPLY=($(compgen -W $'bash\nzsh\nfish' -- "$cur"))
            return ;;
    esac
    case $cur in
        @*)
            local path
            for path in $(compgen -f -- "${cur#@}"); do
                [[ -d $path ]] && path+=/
                COMPREPLY+=("@$path")
            done
            # A folder: go on typing inside it.
            [[ ${#COMPREPLY[@]} -eq 1 && ${COMPREPLY[0]} == */ ]] && compopt -o nospace 2>/dev/null
            ;;
        -*)
            COMPREPLY=($(compgen -W $'-m\n--model\n-c\n--continue\n--resume\n--completions\n-h\n--help\n-V\n--version' -- "$cur"))
            ;;
    esac
}

complete -F _inputoutput inputoutput io
"#;

const ZSH: &str = r#"#compdef inputoutput io
# zsh completion for inputoutput (and its short name io)
# Load it with: eval "$(inputoutput --completions zsh)" (after compinit),
# or save it as _inputoutput in a folder on $fpath.

_inputoutput_models() {
  local -a names
  names=(${(f)"$(command inputoutput --model-names 2>/dev/null)"})
  _wanted models expl 'model' compadd -a names
}

_inputoutput() {
  # @path in a question: a file to send along.
  if [[ $PREFIX == @* ]]; then
    compset -P '@'
    _files
    return
  fi
  _arguments -s -S \
    '(-m --model)'{-m+,--model=}'[use this model for this run]:model:_inputoutput_models' \
    '(-c --continue --resume)'{-c,--continue}'[continue the last saved conversation]' \
    '(-c --continue --resume)--resume[continue this saved conversation]:conversation:_files -g "*.md"' \
    '(- *)--completions[print the completion script]:shell:(bash zsh fish)' \
    '(- *)'{-h,--help}'[show the help]' \
    '(- *)'{-V,--version}'[show the version]' \
    '*:question:_nothing'
}

if [[ $funcstack[1] == _inputoutput ]]; then
  _inputoutput "$@"
else
  compdef _inputoutput inputoutput io
fi
"#;

const FISH: &str = r#"# fish completion for inputoutput (and its short name io)
# Load it with: inputoutput --completions fish | source

function __inputoutput_at
    set -l token (commandline -ct)
    string match -q -- '@*' $token; or return
    for path in (__fish_complete_path (string sub -s 2 -- $token))
        echo "@$path"
    end
end

for cmd in inputoutput io
    complete -c $cmd -f
    complete -c $cmd -s m -l model -x -a '(command inputoutput --model-names 2>/dev/null)' -d 'Use this model for this run'
    complete -c $cmd -s c -l continue -d 'Continue the last saved conversation'
    complete -c $cmd -l resume -r -F -d 'Continue this saved conversation'
    complete -c $cmd -l completions -x -a 'bash zsh fish' -d 'Print the completion script'
    complete -c $cmd -s h -l help -d 'Show the help'
    complete -c $cmd -s V -l version -d 'Show the version'
    complete -c $cmd -a '(__inputoutput_at)'
end
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_script_covers_both_names_and_all_options() {
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let s = script(shell);
            assert!(s.contains("inputoutput io"), "{shell:?}");
            for option in [
                "model",
                "continue",
                "resume",
                "completions",
                "help",
                "version",
            ] {
                assert!(s.contains(option), "{shell:?} lacks {option}");
            }
            assert!(s.contains("inputoutput --model-names"), "{shell:?}");
        }
    }
}
