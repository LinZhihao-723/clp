#!/usr/bin/env bash
# Stops the deployment of setup.sh, saves its container logs, and removes its containers, networks and volumes.
#   teardown.sh <directory of setup.sh>
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")"); W=$(readlink -f "$1")
. "$HERE/env.sh"
export CLP_PACKAGE=unused
deployment=$HERE/../dataset/deployment.sh
[[ -e $W/deployment/var/log/instance-id ]] || { echo "nothing was started in $W"; exit 0; }
project=$("$deployment" project "$W/deployment")
containers=$(docker ps -aq --filter "label=com.docker.compose.project=$project")
[[ -z $containers ]] || volumes=$(docker inspect \
    --format '{{range .Mounts}}{{if eq .Type "volume"}}{{println .Name}}{{end}}{{end}}' $containers | sort -u)
"$deployment" stop "$W/deployment" > "$W/stop.log" 2>&1 || { tail -n 20 "$W/stop.log"; exit 1; }
for volume in ${volumes:-}; do
    ! docker volume inspect "$volume" > /dev/null 2>&1 || docker volume rm "$volume" > /dev/null
done
echo "left of $project: $(docker ps -aq --filter "label=com.docker.compose.project=$project" | wc -l) containers," \
    "$(docker network ls -q --filter "label=com.docker.compose.project=$project" | wc -l) networks," \
    "$(docker volume ls -q --filter "label=com.docker.compose.project=$project" | wc -l) volumes"
