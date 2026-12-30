"""One module per engine. `ADAPTERS` maps the name on the runner's command line to it."""

ADAPTERS = {
    "clp-map": ("adapters.clp_map", "ClpMapAdapter"),
    "presto": ("adapters.presto", "PrestoAdapter"),
    "made-up": ("adapters.made_up", "MadeUpAdapter"),
}
