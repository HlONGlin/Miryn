package io.miryn.desktop

import android.content.Context
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import org.json.JSONArray
import org.json.JSONObject
import java.net.Inet4Address
import java.net.Inet6Address
import java.net.InetAddress
import java.net.NetworkInterface

internal object MeshSnapshot {
    val packages = mapOf(
        "tailscale" to "com.tailscale.ipn",
        "zerotier" to "com.zerotier.one",
        "netbird" to "io.netbird.client",
        "wireguard" to "com.wireguard.android",
    )

    private data class Address(val ip: InetAddress, val prefix: Int) {
        val fake: Boolean get() = ip is Inet4Address &&
            ip.address[0] == 198.toByte() && ip.address[1].toInt() in 18..19
        val usable: Boolean get() = !fake && !ip.isLoopbackAddress && !ip.isAnyLocalAddress &&
            !ip.isLinkLocalAddress && !ip.isMulticastAddress
        val cgnat: Boolean get() = ip is Inet4Address &&
            ip.address[0].toInt() == 100 && ip.address[1].toInt() in 64..127
        val tailnet: Boolean get() = ip is Inet6Address &&
            ip.hostAddress.orEmpty().startsWith("fd7a:115c:a1e0:", ignoreCase = true)
    }

    private data class Tunnel(
        val addresses: List<Address>,
        val mtu: Int,
        val owner: Array<String>? = null,
    )

    @Suppress("DEPRECATION")
    fun read(context: Context): String {
        val pm = context.packageManager
        val installed = packages.mapValues { (_, name) ->
            try {
                pm.getApplicationInfo(name, 0)
                true
            } catch (_: PackageManager.NameNotFoundException) {
                false
            }
        }
        val tunnels = mutableMapOf<String, Tunnel>()
        runCatching {
            val manager = context.getSystemService(ConnectivityManager::class.java)
            for (network in manager.allNetworks) {
                val capabilities = manager.getNetworkCapabilities(network) ?: continue
                if (!capabilities.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) continue
                val link = manager.getLinkProperties(network) ?: continue
                val name = link.interfaceName ?: continue
                val owner = if (Build.VERSION.SDK_INT >= 29 && capabilities.ownerUid >= 0) {
                    pm.getPackagesForUid(capabilities.ownerUid)
                } else null
                val mtu = if (Build.VERSION.SDK_INT >= 29) link.mtu else 0
                tunnels[name] = Tunnel(link.linkAddresses.map { Address(it.address, it.prefixLength) }, mtu, owner)
            }
        }
        runCatching {
            for (adapter in NetworkInterface.getNetworkInterfaces()?.toList().orEmpty()) {
                val name = adapter.name
                if (name !in tunnels && listOf("tun", "tap", "wg", "zt", "tailscale", "netbird")
                        .none { name.startsWith(it, ignoreCase = true) }) continue
                if (!adapter.isUp || adapter.isLoopback) continue
                val previous = tunnels[name]
                tunnels[name] = Tunnel(
                    (previous?.addresses.orEmpty() + adapter.interfaceAddresses.map {
                        Address(it.address, it.networkPrefixLength.toInt())
                    }).distinct(),
                    adapter.mtu.takeIf { it > 0 } ?: previous?.mtu ?: 0,
                    previous?.owner,
                )
            }
        }

        val networks = mutableMapOf<String, MutableList<Address>>()
        val running = mutableSetOf<String>()
        fun available(kind: String) = installed[kind] == true
        for ((interfaceName, tunnel) in tunnels) {
            if (tunnel.addresses.any { it.fake }) continue
            val addresses = tunnel.addresses.filter { it.usable }
            val name = interfaceName.lowercase()
            val kind = when {
                tunnel.owner != null -> packages.entries.firstOrNull { it.value in tunnel.owner }?.key
                name.startsWith("tailscale") || addresses.any { it.tailnet } -> "tailscale"
                name.startsWith("zt") || tunnel.mtu == 2800 -> "zerotier"
                name.startsWith("netbird") -> "netbird"
                name.startsWith("wg") -> "wireguard"
                addresses.any { it.cgnat } -> when {
                    available("tailscale") && !available("netbird") -> "tailscale"
                    available("netbird") && !available("tailscale") -> "netbird"
                    else -> null
                }
                name.startsWith("tun") && available("zerotier") &&
                    !available("wireguard") && !available("netbird") &&
                    addresses.any { it.ip is Inet4Address && it.ip.isSiteLocalAddress } -> "zerotier"
                else -> null
            }
            if (kind != null && available(kind)) {
                running.add(kind)
                networks.getOrPut(kind) { mutableListOf() }.addAll(addresses)
            }
        }
        return JSONObject().apply {
            for (kind in packages.keys) {
                val addresses = JSONArray()
                for (entry in networks[kind].orEmpty().distinct()) {
                    addresses.put(JSONObject()
                        .put("ip", entry.ip.hostAddress?.substringBefore('%'))
                        .put("prefix", entry.prefix))
                }
                put(kind, JSONObject().put("installed", available(kind))
                    .put("running", kind in running).put("addresses", addresses))
            }
        }.toString()
    }
}
