# bash completion for logbook
_logbook() {
    local cur=${COMP_WORDS[COMP_CWORD]}
    local prev=${COMP_WORDS[COMP_CWORD-1]}
    if [[ $COMP_CWORD -eq 1 ]]; then
        COMPREPLY=($(compgen -W "toggle show hide start stop mark frame greenroom dictate queue transcribe brief queue-brief copy followups sync-append meta list bar status doctor setup daemon restart help --version" -- "$cur"))
        return
    fi
    case $prev in
        --kind) COMPREPLY=($(compgen -W "mark decision action question quote" -- "$cur")); return ;;
        --target | --device) COMPREPLY=($(compgen -f -- "$cur")); return ;;
        --at | --title | --meeting | --join-url) return ;;
    esac
    case ${COMP_WORDS[1]} in
        toggle) COMPREPLY=($(compgen -W "--center meeting screen" -- "$cur")) ;;
        show) COMPREPLY=($(compgen -W "--center --json --raw --brief --marks --for-agent latest" -- "$cur") $(compgen -d -- "$cur")) ;;
        start) COMPREPLY=($(compgen -W "meeting screen" -- "$cur")) ;;
        stop) COMPREPLY=($(compgen -W "meeting screen" -- "$cur")) ;;
        mark) COMPREPLY=($(compgen -W "--kind --at --prompt --center" -- "$cur")) ;;
        frame) COMPREPLY=($(compgen -W "--at --json latest" -- "$cur") $(compgen -f -- "$cur")) ;;
        greenroom) COMPREPLY=($(compgen -W "--meeting --join-url --device" -- "$cur")) ;;
        dictate) COMPREPLY=($(compgen -W "--json toggle start stop cancel status history" -- "$cur")) ;;
        queue) COMPREPLY=($(compgen -W "" -- "$cur") $(compgen -d -- "$cur")) ;;
        transcribe) COMPREPLY=($(compgen -W "" -- "$cur") $(compgen -d -- "$cur")) ;;
        brief) COMPREPLY=($(compgen -W "latest" -- "$cur") $(compgen -d -- "$cur")) ;;
        queue-brief) COMPREPLY=($(compgen -W "" -- "$cur") $(compgen -d -- "$cur")) ;;
        copy) COMPREPLY=($(compgen -W "--brief --for-agent --path latest" -- "$cur") $(compgen -d -- "$cur")) ;;
        followups) COMPREPLY=($(compgen -W "--apply latest" -- "$cur") $(compgen -d -- "$cur")) ;;
        sync-append) COMPREPLY=($(compgen -W "--target --dry-run latest" -- "$cur") $(compgen -d -- "$cur")) ;;
        meta) COMPREPLY=($(compgen -W "--title latest" -- "$cur") $(compgen -d -- "$cur")) ;;
        list) COMPREPLY=($(compgen -W "--json" -- "$cur")) ;;
        status) COMPREPLY=($(compgen -W "--json" -- "$cur")) ;;
        doctor) COMPREPLY=($(compgen -W "--json" -- "$cur")) ;;
        setup) COMPREPLY=($(compgen -W "--systemd" -- "$cur")) ;;
    esac
}

complete -F _logbook logbook
