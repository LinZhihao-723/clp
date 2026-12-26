# syntax=docker/dockerfile:1

ARG CLP_SPIDER_WORKER_IMAGE
FROM ${CLP_SPIDER_WORKER_IMAGE}

COPY --link ./build/clp-velox/libclp_velox.so /opt/clp/lib/
