"""One module per engine. `ADAPTERS` maps the name on the runner's command line to it."""

ADAPTERS = {
    "clp-velox": ("adapters.clp_velox", "ClpVeloxAdapter"),
    "clp-s": ("adapters.clp_s", "ClpSAdapter"),
    "presto": ("adapters.presto", "PrestoAdapter"),
}
