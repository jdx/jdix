"""Discovery outcomes a page retries. Dependency-free, so job summaries can share them."""

RETRYABLE = ("transport_failure_", "http_5")
# Failures a page retries once before holding the job.
RETRY_ONCE = frozenset({"http_403", "http_429", "unsuccessful_build", "finished_build_failure"})
