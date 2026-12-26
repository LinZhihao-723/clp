# Velox asks for simdjson 4.1.0, and the package file of 4.6.4 (CLP's version) only accepts requests for 4.6.x. Nothing
# built here uses simdjson, and one library must not hold two versions of it. The version is spelled out because CMake
# otherwise forwards the one of the outer call.
find_package(simdjson 4.6.4 EXACT CONFIG REQUIRED)
