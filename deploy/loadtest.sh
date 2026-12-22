#!/bin/sh
# Load-tests the server in Docker on two cores of its own, like a small VPS. The fake users get the rest.
#   deploy/loadtest.sh <users> [seconds=20] [prefs]     env: IMAGE (default passerby), RATE (default 5000/s)
# Build both images first; see README.md, "Load test".
set -eu
image=${IMAGE:-passerby} name=${IMAGE:-passerby}-srv
users=$1 secs=${2:-20} prefs=${3:-}
docker rm -f $name >/dev/null 2>&1 || true
trap 'docker rm -f "$name" >/dev/null 2>&1' EXIT
docker run -d --name $name --cpuset-cpus 0,1 --ulimit nofile=1048576:1048576 \
  --sysctl net.core.somaxconn=65535 -e MAX_PER_IP=1000000 "$image" >/dev/null
cpu() { docker exec $name awk '/^usage_usec/{print $2}' /sys/fs/cgroup/cpu.stat; }
docker run --rm -e RATE="${RATE:-5000}" --cpuset-cpus "2-$(($(docker info --format "{{.NCPU}}") - 1))" --network container:$name --ulimit nofile=1048576:1048576 passerby-load \
  loadtest 127.0.0.1:3000 "$users" "$secs" $prefs | while read -r line; do
  echo "$line"
  case $line in
    steady*) c0=$(cpu) ;;
    users=*) c1=$(cpu)
      rss=$(docker exec $name awk '/VmRSS/{print $2}' /proc/1/status)
      awk -v r="$rss" -v u="$users" -v c="$((c1 - c0))" -v s="$secs" 'BEGIN{
        printf "server   rss=%.0fMB (%.1fKB/user) cpu=%.0f%% of one core\n",
        r/1024, r/u, c/s/10000}' ;;
  esac
done
