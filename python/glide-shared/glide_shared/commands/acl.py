# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""Parsing helpers for ``ACL`` commands.

RESP3 sends ``ACL GETUSER`` and ``ACL LOG`` replies as maps, while RESP2 sends
flat arrays. These helpers return the RESP3 shape for both protocols.
"""

from __future__ import annotations

from typing import Any, Dict, List, Optional

from glide_shared.constants import TClusterResponse


def _to_dict(value: Any) -> Dict[bytes, Any]:
    if isinstance(value, dict):
        return value
    fields = iter(value)
    return dict(zip(fields, fields))


def _parse_acl_getuser(response: Any) -> Optional[Dict[bytes, Any]]:
    """Parses an ``ACL GETUSER`` reply."""
    if response is None:
        return None
    user = _to_dict(response)
    flags = user.get(b"flags")
    if isinstance(flags, list):
        user[b"flags"] = set(flags)
    selectors = user.get(b"selectors")
    if isinstance(selectors, list):
        user[b"selectors"] = [_to_dict(selector) for selector in selectors]
    return user


def _parse_acl_getuser_cluster(
    response: Any,
) -> TClusterResponse[Optional[Dict[bytes, Any]]]:
    """Parses a cluster ``ACL GETUSER`` reply, which maps node addresses to
    replies when the command ran on more than one node."""
    if isinstance(response, dict) and b"flags" not in response:
        return {addr: _parse_acl_getuser(user) for addr, user in response.items()}
    return _parse_acl_getuser(response)


def _parse_acl_log(response: List[Any]) -> List[Dict[bytes, Any]]:
    """Parses an ``ACL LOG`` reply."""
    entries = []
    for entry in response:
        fields = _to_dict(entry)
        age = fields.get(b"age-seconds")
        if isinstance(age, bytes):
            fields[b"age-seconds"] = float(age)
        entries.append(fields)
    return entries


def _parse_acl_log_cluster(response: Any) -> TClusterResponse[List[Dict[bytes, Any]]]:
    """Parses a cluster ``ACL LOG`` reply, which maps node addresses to replies
    when the command ran on more than one node."""
    if isinstance(response, dict):
        return {addr: _parse_acl_log(log) for addr, log in response.items()}
    return _parse_acl_log(response)
