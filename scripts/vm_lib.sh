#!/usr/bin/env bash
# Shared by the laptop scripts that drive the VMs through the jump host (run_nbd_check.sh,
# run_sweep.sh). Source it after config.sh, and after transport_settings (start_server uses
# LISTENING). Provides:
#   on IP COMMAND        run COMMAND on that VM, its output prefixed with the VM's IP
#   step TEXT            print a timestamped step heading
#   server_busy          true if something already listens on the server's port
#   start_server TRACE   pull, build and start the server (TRACE 0 or 1) in the background, and wait
#                        until it listens; needs TRANSPORT, ENCODING and STORAGE
#   stop_server          stop it with SIGTERM, which saves its data, and wait for it to exit

opts=(-i "$SSH_KEY" -o "ProxyCommand=ssh -i $SSH_KEY -W %h:%p $JUMP_HOST" -o ConnectTimeout=10
	-o ServerAliveInterval=15)
server_log="$REMOTE_DIR/rcp_server.log"
server_pid_file=/run/rcp_server.pid

on() {
	local ip="$1"
	shift
	ssh "${opts[@]}" "$SSH_USER@$ip" "$@" 2>&1 | sed -u "s/^/[$ip] /"
	return "${PIPESTATUS[0]}"
}

step() {
	echo "== [$(date +%T)] $*"
}

server_busy() {
	on "$SERVER_IP" "ss -ltnH 'sport = :$SERVER_PORT' | grep -q . || ss -lunH 'sport = :$SERVER_PORT' | grep -q ."
}

start_server() {
	local trace="$1"
	on "$SERVER_IP" "cd $REMOTE_DIR || exit 1
		TRACE=$trace TRACE_DIR=$TRACE_DIR TRANSPORT=$TRANSPORT ENCODING=$ENCODING STORAGE=$STORAGE setsid nohup scripts/server.sh > $server_log 2>&1 < /dev/null &
		echo \$! > $server_pid_file
		echo \"started scripts/server.sh (PID \$!); it pulls, builds, then listens. Log: $server_log\"" || return 1
	on "$SERVER_IP" "
		for i in \$(seq 600); do
			if ! kill -0 \$(cat $server_pid_file) 2>/dev/null; then
				echo '!! the server exited:'; tail -n 20 $server_log; exit 1
			fi
			if $LISTENING 'sport = :$SERVER_PORT' | grep -q .; then
				tail -n 2 $server_log; echo 'the server is listening on port $SERVER_PORT'; exit 0
			fi
			(( i % 20 == 0 )) && echo \"  still waiting for the server (\$((i / 2)) s)\"
			sleep 0.5
		done
		echo '!! the server did not start listening in 5 minutes'; exit 1"
}

stop_server() {
	on "$SERVER_IP" "
		pid=\$(cat $server_pid_file 2>/dev/null)
		if [[ -z \$pid ]] || ! kill -0 \$pid 2>/dev/null; then pid=\$(pgrep -f '[r]cp_implementation server' | head -n 1); fi
		if [[ -n \$pid ]]; then
			echo \"stopping the server (PID \$pid)\"
			kill -TERM \$pid
			for _ in \$(seq 100); do kill -0 \$pid 2>/dev/null || break; sleep 0.1; done
			kill -0 \$pid 2>/dev/null && echo '!! the server is still running after 10 s'
		else
			echo 'the server is not running'
		fi
		rm -f $server_pid_file"
}
