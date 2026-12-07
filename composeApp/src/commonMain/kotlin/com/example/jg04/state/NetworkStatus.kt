package com.example.jg04.state

import uniffi.rust_api.NetworkStatusListener
import uniffi.rust_api.UiNetworkStatus

sealed interface NetworkOverlayState {
    data object NotStarted : NetworkOverlayState
    data object Starting : NetworkOverlayState
    data class Running(val status: UiNetworkStatus) : NetworkOverlayState
    data object Failed : NetworkOverlayState
}

class NetworkStatusListenerImpl(
    private val onStatus: (UiNetworkStatus) -> Unit
) : NetworkStatusListener {
    override fun onStatusChanged(status: UiNetworkStatus) {
        onStatus(status)
    }
}
