# fish completion for logbook
set -l commands toggle show hide start stop mark frame greenroom dictate queue transcribe brief queue-brief copy followups sync-append meta list bar status doctor setup daemon restart help
complete -c logbook -f
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -l version -d 'print the version'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a toggle -d 'open or close the drawer, or start or stop a recording'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a show -d 'open the drawer, or print a meeting'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a hide -d 'close the drawer'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a start -d 'start a recording'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a stop -d 'stop one recording, or everything'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a mark -d 'mark this moment of the meeting'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a frame -d 'grab a frame from a screen capture to Lineside'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a greenroom -d 'check your camera, mic and lights before a call'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a dictate -d 'dictate with the configured backend'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a queue -d 'queue a meeting for a transcript'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a transcribe -d 'transcribe a meeting now'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a brief -d 'write the brief of a meeting'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a queue-brief -d 'queue a meeting for a brief'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a copy -d 'copy a transcript, brief or agent packet'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a followups -d 'list or add candidate follow-ups'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a sync-append -d 'append a brief to a sync note'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a meta -d 'set the title of a meeting'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a list -d 'recent recordings'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a bar -d 'the bar module (JSON lines)'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a status -d 'what records and who has the mic'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a doctor -d 'check the setup'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a setup -d 'add the Switchyard tasks, and a user service'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a daemon -d 'run the daemon in the foreground'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a restart -d 'restart the daemon and the drawer'
complete -c logbook -n "not __fish_seen_subcommand_from $commands" -a help -d 'show the usage'
complete -c logbook -n "__fish_seen_subcommand_from toggle" -a "meeting screen"
complete -c logbook -n "__fish_seen_subcommand_from toggle" -l center
complete -c logbook -n "__fish_seen_subcommand_from show" -a "latest"
complete -c logbook -n "__fish_seen_subcommand_from show" -a "(__fish_complete_directories)"
complete -c logbook -n "__fish_seen_subcommand_from show" -l center
complete -c logbook -n "__fish_seen_subcommand_from show" -l json
complete -c logbook -n "__fish_seen_subcommand_from show" -l raw
complete -c logbook -n "__fish_seen_subcommand_from show" -l brief
complete -c logbook -n "__fish_seen_subcommand_from show" -l marks
complete -c logbook -n "__fish_seen_subcommand_from show" -l for-agent
complete -c logbook -n "__fish_seen_subcommand_from start" -a "meeting screen"
complete -c logbook -n "__fish_seen_subcommand_from stop" -a "meeting screen"
complete -c logbook -n "__fish_seen_subcommand_from mark" -l kind -x -a "mark decision action question quote"
complete -c logbook -n "__fish_seen_subcommand_from mark" -l at -x
complete -c logbook -n "__fish_seen_subcommand_from mark" -l prompt
complete -c logbook -n "__fish_seen_subcommand_from mark" -l center
complete -c logbook -n "__fish_seen_subcommand_from frame" -a "latest"
complete -c logbook -n "__fish_seen_subcommand_from frame" -l at -x
complete -c logbook -n "__fish_seen_subcommand_from frame" -l json
complete -c logbook -n "__fish_seen_subcommand_from greenroom" -l meeting -x
complete -c logbook -n "__fish_seen_subcommand_from greenroom" -l join-url -x
complete -c logbook -n "__fish_seen_subcommand_from greenroom" -l device -r -F
complete -c logbook -n "__fish_seen_subcommand_from dictate" -a "toggle start stop cancel status history"
complete -c logbook -n "__fish_seen_subcommand_from dictate" -l json
complete -c logbook -n "__fish_seen_subcommand_from queue" -a "(__fish_complete_directories)"
complete -c logbook -n "__fish_seen_subcommand_from transcribe" -a "(__fish_complete_directories)"
complete -c logbook -n "__fish_seen_subcommand_from brief" -a "latest"
complete -c logbook -n "__fish_seen_subcommand_from brief" -a "(__fish_complete_directories)"
complete -c logbook -n "__fish_seen_subcommand_from queue-brief" -a "(__fish_complete_directories)"
complete -c logbook -n "__fish_seen_subcommand_from copy" -a "latest"
complete -c logbook -n "__fish_seen_subcommand_from copy" -a "(__fish_complete_directories)"
complete -c logbook -n "__fish_seen_subcommand_from copy" -l brief
complete -c logbook -n "__fish_seen_subcommand_from copy" -l for-agent
complete -c logbook -n "__fish_seen_subcommand_from copy" -l path
complete -c logbook -n "__fish_seen_subcommand_from followups" -a "latest"
complete -c logbook -n "__fish_seen_subcommand_from followups" -a "(__fish_complete_directories)"
complete -c logbook -n "__fish_seen_subcommand_from followups" -l apply
complete -c logbook -n "__fish_seen_subcommand_from sync-append" -a "latest"
complete -c logbook -n "__fish_seen_subcommand_from sync-append" -a "(__fish_complete_directories)"
complete -c logbook -n "__fish_seen_subcommand_from sync-append" -l target -r -F
complete -c logbook -n "__fish_seen_subcommand_from sync-append" -l dry-run
complete -c logbook -n "__fish_seen_subcommand_from meta" -a "latest"
complete -c logbook -n "__fish_seen_subcommand_from meta" -a "(__fish_complete_directories)"
complete -c logbook -n "__fish_seen_subcommand_from meta" -l title -x
complete -c logbook -n "__fish_seen_subcommand_from list" -l json
complete -c logbook -n "__fish_seen_subcommand_from status" -l json
complete -c logbook -n "__fish_seen_subcommand_from doctor" -l json
complete -c logbook -n "__fish_seen_subcommand_from setup" -l systemd
