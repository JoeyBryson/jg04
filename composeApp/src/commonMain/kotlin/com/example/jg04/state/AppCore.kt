package com.example.jg04.state

import com.example.jg04.KotlinLogger
import com.example.jg04.NativeLogListener
import com.example.jg04.testing.AppBackgroundTicker
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import uniffi.rust_api.DbManager
import uniffi.rust_api.NwCoreInterface
import uniffi.rust_api.addSampleMessage
import uniffi.rust_api.registerUiEventListener
import uniffi.rust_api.registerNativeLogListener
import uniffi.rust_api.setSecretKey
import uniffi.rust_api.printEndpointId
import uniffi.rust_api.deleteDb

object AppCore {

    private var initialized = false

    lateinit var _dbPath: String
        private set

    lateinit var dbManager: DbManager
        private set

    lateinit var ticker: AppBackgroundTicker
        private set

    private val dbEventListener = UiEventListenerImpl()
    private val _networkStatus = MutableStateFlow<NetworkOverlayState>(
        NetworkOverlayState.NotStarted
    )
    val networkStatus: StateFlow<NetworkOverlayState> = _networkStatus.asStateFlow()
    private val networkStatusListener = NetworkStatusListenerImpl { status ->
        _networkStatus.value = NetworkOverlayState.Running(status)
    }

    lateinit var nwCore: NwCoreInterface
        private set

    fun getChatHeadersInvalidation(): SharedFlow<Unit> =
        dbEventListener.chatHeadersInvalidated

    fun getContactsInvalidation(): SharedFlow<Unit> =
        dbEventListener.contactsInvalidated

    fun getChatDataInvalidation(): SharedFlow<String> =
        dbEventListener.chatDataInvalidated

    fun isNwCoreInitialized(): Boolean =
        ::nwCore.isInitialized

    fun reset_db() {
        dbManager = DbManager.spawn(_dbPath)
    }

    fun initialize(dbPath: String) {
//        deleteDb(dbPath)
//        resetDbForWal(dbPath)
//        addSampleData(dbPath)

        registerNativeLogListener(NativeLogListener())

        _dbPath = dbPath

        KotlinLogger.info(
            "AppCore",
            "Initializing Native Core Components..."
        )

        runCatching {
            dbManager = DbManager.spawn(_dbPath)

            start_listener()
        }.onFailure { exception ->
            KotlinLogger.error(
                "AppCore",
                "Initialization failed: ${exception.message}"
            )
            return
        }

//        start_ticker()

        KotlinLogger.info(
            "AppCore",
            "Initialization complete."
        )

        initialized = true
    }

    fun setProfile(name: String) {
        runCatching {
            val dbClient = dbManager.spawnClient()
            setSecretKey(dbClient, name)
        }.onFailure { exception ->
            KotlinLogger.error(
                "AppCore",
                "Failed to set profile: ${exception.message}"
            )
        }

        val dbClient = dbManager.spawnClient()
        printEndpointId(dbClient)
    }

    fun start_listener() {
        runCatching {
            registerUiEventListener(dbEventListener)
        }.onFailure { exception ->
            KotlinLogger.error(
                "AppCore",
                "Failed to register UI event listener: ${exception.message}"
            )
            return
        }

        dbEventListener.start(
            CoroutineScope(Dispatchers.Default)
        )
    }

    fun start_ticker() {
        runCatching {
            val client = dbManager.spawnClient()

            ticker = AppBackgroundTicker(
                CoroutineScope(Dispatchers.Default),
                dbClient = client,
                onTick = { count ->
                    addSampleMessage(client, count)
                }
            )

            ticker.start()
        }.onFailure { exception ->
            KotlinLogger.error(
                "AppCore",
                "Failed to start ticker: ${exception.message}"
            )
        }
    }

    fun startNetworking() {
        spawnNwCore()
    }

    fun notifyNetworkChange() {
        if (!::nwCore.isInitialized) {
            return
        }

        runCatching {
            nwCore.notifyNetworkChange()
        }.onFailure { exception ->
            KotlinLogger.warn(
                "AppCore",
                "Failed to notify NW core of network change: ${exception.message}"
            )
        }
    }

    fun spawnNwCore() {
        if (::nwCore.isInitialized) {
            KotlinLogger.warn(
                "AppCore",
                "NW core already exists. Skipping."
            )
            return
        }

        _networkStatus.value = NetworkOverlayState.Starting

        runCatching {
            val core = NwCoreInterface.spawn(
                dbManager.spawnClient()
            )
            core.registerNetworkStatusListener(networkStatusListener)
            core
        }.onSuccess { core ->
            nwCore = core

            KotlinLogger.info(
                "AppCore",
                "NW core spawned successfully."
            )
        }.onFailure { exception ->
            _networkStatus.value = NetworkOverlayState.Failed
            KotlinLogger.error(
                "AppCore",
                "Failed to spawn NW core: ${exception.message}"
            )
        }
    }
}

interface DbManagerProvider {
    val dbManager: DbManager
}