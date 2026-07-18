package dev.local.audiosink

import android.Manifest
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.widget.Button
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat

class MainActivity : AppCompatActivity() {

    private lateinit var statusText: TextView
    private lateinit var packetsText: TextView
    private lateinit var framesText: TextView
    private lateinit var underrunText: TextView
    private lateinit var gapsText: TextView

    private var service: PlaybackService? = null
    private var bound = false

    private val pollHandler = Handler(Looper.getMainLooper())
    private val pollRunnable = object : Runnable {
        override fun run() {
            updateUi()
            pollHandler.postDelayed(this, 500)
        }
    }

    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, binder: IBinder?) {
            service = (binder as PlaybackService.LocalBinder).getService()
            bound = true
        }

        override fun onServiceDisconnected(name: ComponentName?) {
            service = null
            bound = false
        }
    }

    private val notificationPermissionLauncher =
        registerForActivityResult(androidx.activity.result.contract.ActivityResultContracts.RequestPermission()) { }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)

        statusText = findViewById(R.id.statusText)
        packetsText = findViewById(R.id.packetsText)
        framesText = findViewById(R.id.framesText)
        underrunText = findViewById(R.id.underrunText)
        gapsText = findViewById(R.id.gapsText)

        findViewById<Button>(R.id.startButton).setOnClickListener { startPlayback() }
        findViewById<Button>(R.id.stopButton).setOnClickListener { stopPlayback() }

        requestNotificationPermissionIfNeeded()

        // M1 #4: auto-start the service on launch (it's exported=false now, so the host side
        // starts playback via `adb shell am start -n dev.local.audiosink/.MainActivity`
        // instead of starting the service directly).
        startPlayback()
    }

    override fun onStart() {
        super.onStart()
        pollHandler.post(pollRunnable)
    }

    override fun onStop() {
        super.onStop()
        pollHandler.removeCallbacks(pollRunnable)
    }

    override fun onDestroy() {
        super.onDestroy()
        if (bound) {
            unbindService(connection)
            bound = false
        }
    }

    private fun requestNotificationPermissionIfNeeded() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            if (ContextCompat.checkSelfPermission(
                    this,
                    Manifest.permission.POST_NOTIFICATIONS
                ) != PackageManager.PERMISSION_GRANTED
            ) {
                notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
        }
    }

    private fun startPlayback() {
        val intent = Intent(this, PlaybackService::class.java)
        ContextCompat.startForegroundService(this, intent)
        bindToService()
    }

    private fun stopPlayback() {
        if (bound) {
            unbindService(connection)
            bound = false
            service = null
        }
        stopService(Intent(this, PlaybackService::class.java))
        updateUi()
    }

    private fun bindToService() {
        bindService(Intent(this, PlaybackService::class.java), connection, Context.BIND_AUTO_CREATE)
    }

    private fun updateUi() {
        val svc = service
        if (svc == null || !bound) {
            statusText.text = "Status: stopped"
            packetsText.text = "Packets: 0"
            framesText.text = "Frames written: 0"
            underrunText.text = "Underruns: 0"
            gapsText.text = "Seq gaps: 0"
            return
        }
        val status = svc.getStatus()
        val stateLabel = when (status.state) {
            PlaybackService.State.STOPPED -> "stopped"
            PlaybackService.State.LISTENING -> "listening"
            PlaybackService.State.CONNECTED -> "connected"
        }
        statusText.text = "Status: $stateLabel"
        packetsText.text = "Packets: ${status.packetsReceived}"
        framesText.text = "Frames written: ${status.framesWritten}"
        underrunText.text = "Underruns: ${status.underrunCount}"
        gapsText.text = "Seq gaps: ${status.seqGaps}"
    }
}
