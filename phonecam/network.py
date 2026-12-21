"""LAN IPv4 detection with smart prioritization of Wi-Fi / Ethernet adapters."""

from __future__ import annotations

import ipaddress
import re
import socket
import subprocess
from dataclasses import dataclass


@dataclass(frozen=True)
class NetworkInterface:
    ip: str
    name: str
    score: int


_VIRTUAL_KEYWORDS = (
    "vethernet",
    "wsl",
    "hyper-v",
    "docker",
    "vmware",
    "virtualbox",
    "vbox",
    "tailscale",
    "zerotier",
    "wireguard",
    "wintun",
    "amnezia",
    "openvpn",
    "tap-",
    "tun",
    "loopback",
    "bluetooth",
)

_PREFERRED_KEYWORDS = (
    "wi-fi",
    "wifi",
    "wireless",
    "wlan",
    "ethernet",
    "беспроводн",
    "локальн",
)


def _score_interface(ip: str, name: str, default_ip: str | None) -> int:
    try:
        addr = ipaddress.IPv4Address(ip)
    except ValueError:
        return -1000

    if addr.is_loopback or addr.is_link_local or addr.is_multicast:
        return -500

    score = 0
    low_name = name.lower()

    if ip == default_ip:
        score += 120

    if addr.is_private:
        score += 50
        # 192.168.x.x is overwhelmingly typical home/office Wi-Fi LAN
        if ip.startswith("192.168."):
            score += 40
        elif ip.startswith("10."):
            score += 20
        elif ip.startswith("172."):
            # Often Docker/WSL/Hyper-V unless explicitly preferred
            score += 5

    # Carrier-grade NAT / VPN overlays (100.64.0.0/10, 198.18.0.0/15)
    if ipaddress.IPv4Address(ip) in ipaddress.IPv4Network("100.64.0.0/10"):
        score -= 100
    if ipaddress.IPv4Address(ip) in ipaddress.IPv4Network("198.18.0.0/15"):
        score -= 150

    if any(k in low_name for k in _PREFERRED_KEYWORDS):
        score += 60
    if any(k in low_name for k in _VIRTUAL_KEYWORDS):
        score -= 120

    return score


def _get_default_route_ip() -> str | None:
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
            s.connect(("8.8.8.8", 80))
            ip = s.getsockname()[0]
            if ip and not ip.startswith("127."):
                return ip
    except OSError:
        pass
    return None


def _parse_windows_ipconfig() -> list[tuple[str, str]]:
    """Parse adapter names and IPv4 addresses via ipconfig (no external deps)."""
    results: list[tuple[str, str]] = []
    try:
        proc = subprocess.run(
            ["ipconfig"],
            capture_output=True,
            timeout=5,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        # Windows Russian locale uses cp866 for console tools; fallback gracefully
        raw = proc.stdout
        text = None
        for enc in ("cp866", "utf-8", "cp1251", "latin-1"):
            try:
                text = raw.decode(enc)
                break
            except UnicodeDecodeError:
                continue
        if not text:
            return results

        current_adapter = "Network"
        ip_re = re.compile(r"IPv4[^:]*:\s*(\d+\.\d+\.\d+\.\d+)")
        for line in text.splitlines():
            if not line.strip():
                continue
            if not line.startswith(" ") and line.rstrip().endswith(":"):
                current_adapter = line.rstrip(":").strip()
                continue
            m = ip_re.search(line)
            if m:
                results.append((m.group(1), current_adapter))
    except Exception:
        pass
    return results


def discover_lan_interfaces() -> list[NetworkInterface]:
    """Return sorted list of active IPv4 interfaces (best LAN IP first)."""
    default_ip = _get_default_route_ip()
    found: dict[str, str] = {}

    for ip, name in _parse_windows_ipconfig():
        if ip not in found:
            found[ip] = name

    # Supplement with socket.getaddrinfo in case ipconfig parsing missed anything
    try:
        for info in socket.getaddrinfo(socket.gethostname(), None, socket.AF_INET):
            ip = info[4][0]
            if ip not in found and not ip.startswith("127."):
                found[ip] = "Host IPv4"
    except OSError:
        pass

    if default_ip and default_ip not in found:
        found[default_ip] = "Default Route"

    interfaces = [
        NetworkInterface(ip=ip, name=name, score=_score_interface(ip, name, default_ip))
        for ip, name in found.items()
        if not ip.startswith("127.") and not ip.startswith("169.254.")
    ]
    interfaces.sort(key=lambda x: (-x.score, x.ip))

    if not interfaces:
        interfaces.append(NetworkInterface(ip="127.0.0.1", name="Loopback", score=0))

    return interfaces
