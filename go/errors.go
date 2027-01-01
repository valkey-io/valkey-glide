// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package glide

// #include "lib.h"
import "C"

import (
	"fmt"
	"strings"
)

// RequestError is a request failure with no more specific error type, such as a server error reply.
type RequestError struct {
	msg string
}

func NewRequestError(message string) *RequestError {
	return &RequestError{msg: message}
}

func (e *RequestError) Error() string { return e.msg }

// ConnectionError is a client error that occurs when there is an error while connecting or when a connection
// disconnects.
type ConnectionError struct {
	msg string
}

func NewConnectionError(message string) *ConnectionError {
	return &ConnectionError{msg: message}
}

func (e *ConnectionError) Error() string { return e.msg }

// ExecAbortError is a client error that occurs when a transaction is aborted.
type ExecAbortError struct {
	msg string
}

func NewExecAbortError(message string) *ExecAbortError {
	return &ExecAbortError{msg: message}
}

func (e *ExecAbortError) Error() string { return e.msg }

// TimeoutError is a client error that occurs when a request times out.
type TimeoutError struct {
	msg string
}

func NewTimeoutError(message string) *TimeoutError {
	return &TimeoutError{msg: message}
}

func (e *TimeoutError) Error() string { return e.msg }

// DisconnectError is a client error that indicates a connection problem between Glide and server.
type DisconnectError struct {
	msg string
}

func NewDisconnectError(message string) *DisconnectError {
	return &DisconnectError{msg: message}
}

func (e *DisconnectError) Error() string { return e.msg }

// CircuitBreakerError is thrown when a request is rejected because the client circuit breaker is open.
type CircuitBreakerError struct {
	msg string
}

func (e *CircuitBreakerError) Error() string { return e.msg }

// ClosingError is a client error that indicates that the client has closed and is no longer usable.
type ClosingError struct {
	msg string
}

func NewClosingError(message string) *ClosingError {
	return &ClosingError{msg: message}
}

func (e *ClosingError) Error() string { return e.msg }

// ConfigurationError is a client error that occurs when there is an issue with client configuration.
type ConfigurationError struct {
	msg string
}

func NewConfigurationError(message string) *ConfigurationError {
	return &ConfigurationError{msg: message}
}

func (e *ConfigurationError) Error() string { return e.msg }

type BatchError struct {
	errors []error
}

func NewBatchError(errs []error) *BatchError {
	return &BatchError{errors: errs}
}

func (e *BatchError) Error() string {
	return fmt.Sprintf("there were %d errors while preparing commands in this batch: \n%s",
		len(e.errors), ErrorsToString(e.errors))
}

// Unwrap returns the errors held by the batch error, so that [errors.Is] and [errors.As] can reach each of them.
func (e *BatchError) Unwrap() []error { return e.errors }

func IsError(val any) error {
	if err, ok := val.(error); ok {
		return err
	}
	return nil
}

// GoError converts a C error type to a corresponding Go error.
func GoError(cErrorType uint32, errorMessage string) error {
	switch cErrorType {
	case C.ExecAbort:
		return &ExecAbortError{errorMessage}
	case C.Timeout:
		return &TimeoutError{errorMessage}
	case C.Disconnect:
		return &DisconnectError{errorMessage}
	case C.CircuitBreakerOpen:
		return &CircuitBreakerError{errorMessage}
	case C.Closing:
		return &ClosingError{errorMessage}
	default:
		return &RequestError{errorMessage}
	}
}

// ErrorsToString converts a slice of errors into a single string.
func ErrorsToString(errors []error) string {
	sb := strings.Builder{}
	for _, err := range errors {
		sb.WriteString("- ")
		sb.WriteString(err.Error())
		sb.WriteString("\n")
	}
	return sb.String()
}
