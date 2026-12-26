"""Tests for the clp-json package."""

import json
import logging
import subprocess
import uuid
from pathlib import Path
from typing import Any

import pytest
from pymongo import MongoClient

from tests.binary_tests.clp_s_utils import build_search_cmd, compress, CompressOptions
from tests.package_tests.classes import ClpPackage
from tests.package_tests.clp_json.utils.mode import CLP_JSON_MODE
from tests.package_tests.clp_json.verification.compress import (
    verify_compress_structured_clp_json,
    verify_compress_unstructured_clp_json,
)
from tests.package_tests.utils.compress import (
    CompressArgs,
)
from tests.utils.classes import (
    ClpAction,
    SampleDataset,
    SampleDatasetMetadata,
)
from tests.utils.config import ClpCorePathConfig

logger = logging.getLogger(__name__)


# Pytest markers for this module.
pytestmark = [
    pytest.mark.package,
    pytest.mark.clp_json,
    pytest.mark.parametrize(
        "clp_package", [CLP_JSON_MODE], indirect=True, ids=[CLP_JSON_MODE.mode_name]
    ),
]


@pytest.mark.startstop
def test_clp_json_startstop(clp_package: ClpPackage) -> None:
    """
    Validate that the `clp-json` package starts up successfully.

    :param clp_package:
    """
    assert clp_package


@pytest.mark.compression
@pytest.mark.usefixtures("clear_package_archives")
def test_clp_json_compression_json_multifile(
    clp_package: ClpPackage,
    json_multifile: SampleDataset,
) -> None:
    """
    Validate that the `clp-json` package successfully compresses the `json-multifile` dataset.

    :param clp_package:
    :param json_multifile:
    """
    metadata: SampleDatasetMetadata = json_multifile.metadata
    args: CompressArgs = CompressArgs(
        script_path=clp_package.path_config.compress_path,
        config=clp_package.temp_config_file_path,
        dataset=metadata.dataset_name,
        timestamp_key=metadata.timestamp_key,
        unstructured=metadata.unstructured,
        paths=[json_multifile.logs_path],
    )

    logger.info("Compressing the 'json_multifile' dataset with the 'clp-json' package.")
    action = ClpAction.from_args(args)
    result = action.verify_returncode()
    assert result, result.failure_message

    logger.info("Verifying the compression of the 'json_multifile' dataset.")
    result = verify_compress_structured_clp_json(action, clp_package, json_multifile)
    assert result, result.failure_message


@pytest.mark.compression
@pytest.mark.usefixtures("clear_package_archives")
def test_clp_json_compression_text_multifile(
    clp_package: ClpPackage,
    text_multifile: SampleDataset,
) -> None:
    """
    Validate that the `clp-json` package successfully compresses the `text-multifile` dataset as
    unstructured text.

    :param clp_package:
    :param text_multifile:
    """
    metadata: SampleDatasetMetadata = text_multifile.metadata
    args: CompressArgs = CompressArgs(
        script_path=clp_package.path_config.compress_path,
        config=clp_package.temp_config_file_path,
        dataset=metadata.dataset_name,
        timestamp_key=metadata.timestamp_key,
        unstructured=metadata.unstructured,
        paths=[text_multifile.logs_path],
    )

    logger.info("Compressing the 'text_multifile' dataset with the 'clp-json' package.")
    action = ClpAction.from_args(args)
    result = action.verify_returncode()
    assert result, result.failure_message

    logger.info("Verifying the compression of the 'text_multifile' dataset.")
    result = verify_compress_unstructured_clp_json(action, clp_package, text_multifile)
    assert result, result.failure_message


@pytest.mark.search
@pytest.mark.usefixtures("clear_package_archives")
def test_clp_json_search(clp_package: ClpPackage) -> None:
    """
    Validate that the `clp-json` package successfully searches some dataset.

    :param clp_package:
    """
    # TODO: compress a dataset

    # TODO: check the correctness of the compression

    # TODO: search through that dataset and check the correctness of the search results.

    assert clp_package


@pytest.mark.search
@pytest.mark.parametrize("limit", [None, 7, 2_000])
def test_results_cache_optional_limit(
    clp_package: ClpPackage,
    clp_core_path_config: ClpCorePathConfig,
    tmp_path: Path,
    limit: int | None,
) -> None:
    """An omitted limit returns over 1,000 events; a positive limit retains the latest events."""
    num_events = 1_205
    timestamps = [1_700_000_000_000 + index * 1_000 for index in range(num_events)]
    source = tmp_path / "input.jsonl"
    archives = tmp_path / "archives"
    # Alternate schemas to exercise a limit spanning multiple ERTs.
    source.write_text(
        "".join(
            json.dumps({"timestamp": timestamp, "message": "match", f"field{index % 2}": index})
            + "\n"
            for index, timestamp in enumerate(timestamps)
        )
    )
    binary = clp_core_path_config.clp_s_binary_path
    compression = [str(binary), "c", "--timestamp-key", "timestamp"]
    result = ClpAction.from_cmd([*compression, str(archives), str(source)]).verify_returncode()
    assert result, result.failure_message
    archive_paths = [path for path in archives.iterdir() if path.is_dir()]
    assert len(archive_paths) == 1

    cache = clp_package.clp_config.results_cache
    uri = f"mongodb://{cache.host}:{cache.port}/{cache.db_name}"
    # The package replica set advertises a hostname reachable only inside Docker.
    with MongoClient[dict[str, Any]](uri, directConnection=True) as client:
        collection = client[cache.db_name][f"limit-test-{uuid.uuid4().hex}"]
        command = [
            str(binary),
            "s",
            str(archive_paths[0]),
            "*",
            "results-cache",
            "--uri",
            uri,
            "--collection",
            collection.name,
            "--batch-size",
            "127",
        ]
        if limit is not None:
            command.extend(["--max-num-results", str(limit)])
        try:
            result = ClpAction.from_cmd(command).verify_returncode()
            assert result, result.failure_message
            expected = timestamps if limit is None else timestamps[-limit:]
            assert sorted(doc["timestamp"] for doc in collection.find()) == expected
            # Both streaming and limited output must remain idempotent on a retry.
            result = ClpAction.from_cmd(command).verify_returncode()
            assert result, result.failure_message
            assert collection.count_documents({}) == len(expected)
        finally:
            collection.drop()


@pytest.mark.search
def test_results_cache_result_stats(
    clp_package: ClpPackage,
    clp_core_path_config: ClpCorePathConfig,
    tmp_path: Path,
) -> None:
    """The printed statistics cover exactly the stored results, and are the same on a retry."""
    num_events = 1_205
    timestamps = [1_700_000_000_000 + index * 1_000 for index in range(num_events)]
    ordered_archive, unordered_archive = _compress_shuffled_events(
        clp_core_path_config, tmp_path, timestamps
    )

    cache = clp_package.clp_config.results_cache
    uri = f"mongodb://{cache.host}:{cache.port}/{cache.db_name}"
    # The package replica set advertises a hostname reachable only inside Docker.
    with MongoClient[dict[str, Any]](uri, directConnection=True) as client:
        for archive, query, limit, expected in [
            (ordered_archive, "*", None, timestamps),
            (ordered_archive, "*", 7, timestamps[-7:]),
            (ordered_archive, "*", num_events, timestamps),
            (ordered_archive, "*", 2_000, timestamps),
            (ordered_archive, "message: absent", 7, []),
            (ordered_archive, "absent_field: 1", 7, []),
            (unordered_archive, "*", 7, None),
        ]:
            collection = client[cache.db_name][f"result-stats-test-{uuid.uuid4().hex}"]
            command = [
                *build_search_cmd(clp_core_path_config, archive, query),
                "results-cache",
                "--uri",
                uri,
                "--collection",
                collection.name,
                "--print-result-stats",
            ]
            if limit is not None:
                command.extend(["--max-num-results", str(limit)])
            try:
                for _ in range(2):
                    action = ClpAction.from_cmd(command)
                    result = action.verify_returncode()
                    assert result, result.failure_message
                    lines = action.completed_proc.stdout.splitlines()
                    if expected is None:
                        assert lines == []
                        continue
                    assert sorted(doc["timestamp"] for doc in collection.find()) == expected
                    assert [json.loads(line) for line in lines] == (
                        [{"num_results": len(expected), "min_timestamp": expected[0]}]
                        if expected
                        else []
                    )
            finally:
                collection.drop()


@pytest.mark.search
def test_results_cache_result_ranges(
    clp_package: ClpPackage,
    clp_core_path_config: ClpCorePathConfig,
    tmp_path: Path,
) -> None:
    """The printed ranges split exactly the stored results, and are the same on a retry."""
    num_events = 1_205
    begin = 1_700_000_000_000
    # Every timestamp but the last one occurs twice.
    timestamps = [begin + index // 2 * 1_000 for index in range(num_events)]
    ordered_archive, unordered_archive = _compress_shuffled_events(
        clp_core_path_config, tmp_path, timestamps
    )

    cache = clp_package.clp_config.results_cache
    uri = f"mongodb://{cache.host}:{cache.port}/{cache.db_name}"
    # The package replica set advertises a hostname reachable only inside Docker.
    with MongoClient[dict[str, Any]](uri, directConnection=True) as client:
        # The expected ranges have the index of their minimum timestamp and their number of results.
        for archive, query, limit, max_num_ranges, expected in [
            (ordered_archive, "*", None, 1, [(0, 1_205)]),
            (ordered_archive, "*", 7, 1, [(1_198, 7)]),
            (ordered_archive, "*", 7, 3, [(1_202, 3), (1_199, 3), (1_198, 1)]),
            (ordered_archive, "*", 7, 5, [(1_203, 2), (1_201, 2), (1_199, 2), (1_198, 1)]),
            (ordered_archive, "*", 3, 8, [(1_204, 1), (1_203, 1), (1_202, 1)]),
            (ordered_archive, "*", 2_000, 2, [(602, 603), (0, 602)]),
            (
                ordered_archive,
                "*",
                None,
                8,
                [(1_205 - 151 * count, 151) for count in range(1, 8)] + [(0, 148)],
            ),
            (ordered_archive, "message: absent", 7, 8, None),
            (ordered_archive, "absent_field: 1", 7, 8, None),
            (unordered_archive, "*", 7, 8, None),
        ]:
            collection = client[cache.db_name][f"result-ranges-test-{uuid.uuid4().hex}"]
            command = [
                *build_search_cmd(clp_core_path_config, archive, query),
                "results-cache",
                "--uri",
                uri,
                "--collection",
                collection.name,
                "--print-result-ranges",
                str(max_num_ranges),
            ]
            if limit is not None:
                command.extend(["--max-num-results", str(limit)])
            try:
                for _ in range(2):
                    action = ClpAction.from_cmd(command)
                    result = action.verify_returncode()
                    assert result, result.failure_message
                    lines = action.completed_proc.stdout.splitlines()
                    if expected is None:
                        assert lines == []
                        continue
                    assert collection.count_documents({}) == sum(count for _, count in expected)
                    assert [json.loads(line) for line in lines] == [
                        [
                            {"num_results": count, "min_timestamp": timestamps[index]}
                            for index, count in expected
                        ]
                    ]
            finally:
                collection.drop()


@pytest.mark.search
@pytest.mark.parametrize("output_args", [["--print-result-stats"], ["--print-result-ranges", "8"]])
def test_results_cache_unprintable_result_stats(
    clp_package: ClpPackage,
    clp_core_path_config: ClpCorePathConfig,
    tmp_path: Path,
    output_args: list[str],
) -> None:
    """A search fails if it can't print its statistics or its ranges."""
    source = tmp_path / "input.jsonl"
    source.write_text(json.dumps({"timestamp": 1_700_000_000_000, "message": "match"}) + "\n")
    archives = tmp_path / "archives"
    compress(
        clp_core_path_config,
        archives,
        source,
        options=CompressOptions(timestamp_key="timestamp"),
    )

    cache = clp_package.clp_config.results_cache
    uri = f"mongodb://{cache.host}:{cache.port}/{cache.db_name}"
    # The package replica set advertises a hostname reachable only inside Docker.
    with MongoClient[dict[str, Any]](uri, directConnection=True) as client:
        collection = client[cache.db_name][f"result-stats-test-{uuid.uuid4().hex}"]
        command = [
            *build_search_cmd(clp_core_path_config, archives, "*"),
            "results-cache",
            "--uri",
            uri,
            "--collection",
            collection.name,
            *output_args,
        ]
        try:
            # Every write to `/dev/full` fails with `ENOSPC`.
            with Path("/dev/full").open("w") as full_device:
                completed_proc = subprocess.run(command, check=False, stdout=full_device)
            assert completed_proc.returncode != 0
            assert collection.count_documents({}) == 1
        finally:
            collection.drop()


@pytest.mark.search
def test_results_cache_rejects_zero_result_ranges(
    clp_package: ClpPackage,
    clp_core_path_config: ClpCorePathConfig,
    tmp_path: Path,
) -> None:
    """At least one range is needed, even if no archive has results."""
    cache = clp_package.clp_config.results_cache
    completed_proc = subprocess.run(
        [
            *build_search_cmd(clp_core_path_config, tmp_path, "*"),
            "results-cache",
            "--uri",
            f"mongodb://{cache.host}:{cache.port}/{cache.db_name}",
            "--collection",
            "result-ranges-test-unused",
            "--print-result-ranges",
            "0",
        ],
        check=False,
        capture_output=True,
        text=True,
    )
    assert completed_proc.returncode != 0
    assert "print-result-ranges cannot be 0." in completed_proc.stdout + completed_proc.stderr


def _compress_shuffled_events(
    clp_core_path_config: ClpCorePathConfig, tmp_path: Path, timestamps: list[int]
) -> tuple[Path, Path]:
    """
    Compresses events with alternating schemas that aren't ordered by timestamp.

    :param clp_core_path_config:
    :param tmp_path: The directory for the input and the archives.
    :param timestamps: The timestamps of the events. Their number must not be a multiple of 7.
    :return: The paths of an archive with log order and of one without.
    """
    num_events = len(timestamps)
    source = tmp_path / "input.jsonl"
    source.write_text(
        "".join(
            json.dumps(
                {
                    "timestamp": timestamps[index * 7 % num_events],
                    "message": "match",
                    f"field{index % 2}": index,
                }
            )
            + "\n"
            for index in range(num_events)
        )
    )
    archive_paths: list[Path] = []
    for disable_log_order in [False, True]:
        archives = tmp_path / f"archives-{disable_log_order}"
        compress(
            clp_core_path_config,
            archives,
            source,
            options=CompressOptions(timestamp_key="timestamp", disable_log_order=disable_log_order),
        )
        archive_paths.extend(path for path in archives.iterdir() if path.is_dir())
    ordered_archive, unordered_archive = archive_paths
    return ordered_archive, unordered_archive
