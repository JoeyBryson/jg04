package com.example.jg04

import com.example.jg04.state.NetworkOverlayState
import com.example.jg04.state.NetworkStatusListenerImpl
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs
import uniffi.rust_api.UiNetworkStatus

class ComposeAppCommonTest {

    @Test
    fun example() {
        assertEquals(3, 1 + 2)
    }

    @Test
    fun networkStatusListenerReplacesRetainedState() {
        var state: NetworkOverlayState = NetworkOverlayState.Starting
        val listener = NetworkStatusListenerImpl { status ->
            state = NetworkOverlayState.Running(status)
        }
        val first = UiNetworkStatus(null, 0u, 0u, 1u)
        val second = UiNetworkStatus(null, 1u, 2u, 3u)

        listener.onStatusChanged(first)
        listener.onStatusChanged(second)

        val running = assertIs<NetworkOverlayState.Running>(state)
        assertEquals(second, running.status)
    }
}