#!/usr/bin/env bash
# Runs in the background during CI tests (Linux). When a process takes all
# the memory, GitHub's runner stops responding and the job's log is lost
# (PR #15, first run). This prints free memory and disk once a minute, with
# the tests that are running, and stops the biggest process before memory
# runs out, saying what it was.
set -u
limit_mb=${1:-800}

running_tests() {
    # libtest runs each test on a thread named after it (cut to 15 letters).
    for exe in $(pgrep -f '/target/debug/deps/'); do
        # Test programs, not the compiler (whose arguments name that folder).
        [[ $(readlink /proc/"$exe"/exe) == */target/debug/deps/* ]] || continue
        threads=$(cat /proc/"$exe"/task/*/comm 2>/dev/null | sort | uniq -c | awk '{printf "%s×%s ", $2, $1}')
        echo "[watch]   pid $exe $(tr '\0' ' ' < /proc/"$exe"/cmdline 2>/dev/null | cut -c1-120)"
        echo "[watch]     threads: $threads"
    done
}

n=0
while sleep 2; do
    avail=$(( $(awk '/MemAvailable/ {print $2}' /proc/meminfo) / 1024 ))
    if (( n % 30 == 0 )); then
        disk=$(df -h --output=avail / | tail -1 | tr -d ' ')
        echo "[watch] $(date +%T) memory available: ${avail} MB, disk free: ${disk}"
        running_tests
    fi
    n=$((n + 1))
    if (( avail < limit_mb )); then
        echo "[watch] memory almost gone (${avail} MB left); biggest processes:"
        ps -eo pid,rss,etime,args --sort=-rss | head -6 | cut -c1-200
        running_tests
        pid=$(ps -eo pid --sort=-rss --no-headers | head -1 | tr -d ' ')
        echo "[watch] stopping $pid"
        kill -9 "$pid"
        sleep 5
    fi
done
