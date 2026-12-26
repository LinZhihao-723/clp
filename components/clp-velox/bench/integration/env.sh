# The images and ports of the integration test. Set a variable in the environment to change it.
: "${TAG:=velox}" "${SPIDER_TAG:=aggregator}" "${WORKERS:=8}"
export WORKER_IMAGE=clp-spider-worker-velox:$TAG INGEST_WORKERS=$WORKERS PORT_BASE=${INTEGRATION_PORT_BASE:-59000}
export SPIDER_STORAGE_IMAGE_REF=spider-storage:$SPIDER_TAG SPIDER_SCHEDULER_IMAGE_REF=spider-scheduler:$SPIDER_TAG
export CLP_DISABLE_TELEMETRY=true
