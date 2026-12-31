# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

from typing import Dict, Optional, Type

from glide_shared.protobuf.response_pb2 import RequestErrorType


class GlideError(Exception):
    """
    Base class for errors.
    """

    def __init__(self, message: Optional[str] = None):
        super().__init__(message or "No error message provided")

    def name(self):
        return self.__class__.__name__


class ClosingError(GlideError):
    """
    Errors that report that the client has closed and is no longer usable.
    """

    pass


class RequestError(GlideError):
    """
    Errors that were reported during a request.
    """

    pass


class TimeoutError(RequestError):
    """
    Errors that are thrown when a request times out.
    """

    pass


class ExecAbortError(RequestError):
    """
    Errors that are thrown when a transaction is aborted.
    """

    pass


class ConnectionError(RequestError):
    """
    Errors that are thrown when a connection disconnects.
    These errors can be temporary, as the client will attempt to reconnect.
    """

    pass


class ConfigurationError(RequestError):
    """
    Errors that are thrown when a request cannot be completed in current configuration settings.
    """

    pass


class CircuitBreakerError(RequestError):
    """
    Thrown when a request is rejected because the client circuit breaker is open.
    """

    pass


class RdmaError(RequestError):
    """
    Thrown when an RDMA transfer cannot be completed or RDMA is not supported.
    """

    pass


class LoggerError(GlideError):
    """
    Errors that are thrown when the logger has an error initializing.
    """

    pass


# Built once: each `RequestErrorType.X` access goes through protobuf's Python-level
# `__getattr__`, so comparing against the members one by one costs that per check.
_REQUEST_ERROR_CLASSES: Dict[Optional[RequestErrorType.ValueType], Type[GlideError]] = {
    RequestErrorType.Disconnect: ConnectionError,
    RequestErrorType.ExecAbort: ExecAbortError,
    RequestErrorType.Timeout: TimeoutError,
    RequestErrorType.CircuitBreakerOpen: CircuitBreakerError,
    RequestErrorType.Closing: ClosingError,
    RequestErrorType.Configuration: ConfigurationError,
}


def get_request_error_class(
    error_type: Optional[RequestErrorType.ValueType],
) -> Type[GlideError]:
    return _REQUEST_ERROR_CLASSES.get(error_type, RequestError)


# Mirrors `ConnectionErrorType::Configuration` in ffi/src/lib.rs.
_CONNECTION_ERROR_TYPE_CONFIGURATION = 1


def get_connection_error_class(
    error_type: int, default: Type[Exception] = ClosingError
) -> Type[Exception]:
    """
    The exception to raise for a failed client creation reported by the FFI.

    The core's configuration validation raises ConfigurationError; any other failure raises
    `default`, so its type is unchanged.
    """
    if error_type == _CONNECTION_ERROR_TYPE_CONFIGURATION:
        return ConfigurationError
    return default
