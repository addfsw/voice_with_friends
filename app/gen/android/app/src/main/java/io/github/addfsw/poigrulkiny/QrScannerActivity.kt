package io.github.addfsw.poigrulkiny

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.os.Bundle
import android.view.Gravity
import android.view.View
import android.widget.Button
import android.widget.FrameLayout
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import com.google.zxing.BinaryBitmap
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/// Офлайн-сканер QR-кодов (CameraX + ZXing core) для подключения мамы к каналу
/// или переноса профиля на второе устройство.
class QrScannerActivity : AppCompatActivity() {
  companion object {
    const val EXTRA_QR_TEXT = "qr_text"
    private const val CAMERA_REQ = 77
  }

  private lateinit var previewView: PreviewView
  private val executor = Executors.newSingleThreadExecutor()
  private val done = AtomicBoolean(false)

  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)

    val container = FrameLayout(this).apply {
      setBackgroundColor(Color.BLACK)
    }
    previewView = PreviewView(this)
    container.addView(previewView)

    val frame = View(this).apply {
      background = GradientDrawable().apply {
        setColor(Color.TRANSPARENT)
        setStroke(6, Color.rgb(124, 108, 255))
        cornerRadius = 36f
      }
      layoutParams = FrameLayout.LayoutParams(620, 620, Gravity.CENTER)
    }
    container.addView(frame)

    val hint = TextView(this).apply {
      text = "Наведите камеру на QR-код"
      setTextColor(Color.WHITE)
      textSize = 16f
      gravity = Gravity.CENTER
      setPadding(32, 96, 32, 32)
      layoutParams = FrameLayout.LayoutParams(
        FrameLayout.LayoutParams.MATCH_PARENT,
        FrameLayout.LayoutParams.WRAP_CONTENT,
        Gravity.TOP
      )
    }
    container.addView(hint)

    val cancel = Button(this).apply {
      text = "Отмена"
      setTextColor(Color.WHITE)
      isAllCaps = false
      background = GradientDrawable().apply {
        setColor(Color.argb(180, 30, 32, 40))
        cornerRadius = 28f
      }
      layoutParams = FrameLayout.LayoutParams(420, 120, Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL).apply {
        bottomMargin = 84
      }
      setOnClickListener { finish() }
    }
    container.addView(cancel)

    setContentView(container)

    if (ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) ==
      PackageManager.PERMISSION_GRANTED
    ) {
      startCamera()
    } else {
      ActivityCompat.requestPermissions(this, arrayOf(Manifest.permission.CAMERA), CAMERA_REQ)
    }
  }

  override fun onRequestPermissionsResult(
    requestCode: Int,
    permissions: Array<out String>,
    grantResults: IntArray
  ) {
    super.onRequestPermissionsResult(requestCode, permissions, grantResults)
    if (requestCode == CAMERA_REQ && grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
      startCamera()
    } else {
      finish()
    }
  }

  private fun startCamera() {
    val future = ProcessCameraProvider.getInstance(this)
    future.addListener({
      val provider = try {
        future.get()
      } catch (_: Exception) {
        finish()
        return@addListener
      }

      val preview = Preview.Builder().build().also {
        it.setSurfaceProvider(previewView.surfaceProvider)
      }

      val reader = QRCodeReader()
      val analysis = ImageAnalysis.Builder()
        .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
        .build()

      analysis.setAnalyzer(executor) { image ->
        try {
          if (done.get()) return@setAnalyzer
          val plane = image.planes[0]
          val buffer = plane.buffer
          val bytes = ByteArray(buffer.remaining())
          buffer.get(bytes)

          val source = PlanarYUVLuminanceSource(
            bytes,
            plane.rowStride,
            image.height,
            0,
            0,
            image.width,
            image.height,
            false
          )
          val bitmap = BinaryBitmap(HybridBinarizer(source))
          val result = try {
            reader.decode(bitmap)
          } catch (_: Exception) {
            null
          } finally {
            reader.reset()
          }
          val text = result?.text
          if (!text.isNullOrBlank() &&
            (text.contains("poich-") || text.contains("poidev-") || text.contains("poi-")) &&
            done.compareAndSet(false, true)
          ) {
            runOnUiThread {
              setResult(RESULT_OK, Intent().putExtra(EXTRA_QR_TEXT, text))
              finish()
            }
          }
        } finally {
          image.close()
        }
      }

      try {
        provider.unbindAll()
        provider.bindToLifecycle(this, CameraSelector.DEFAULT_BACK_CAMERA, preview, analysis)
      } catch (_: Exception) {
        finish()
      }
    }, ContextCompat.getMainExecutor(this))
  }

  override fun onDestroy() {
    executor.shutdown()
    super.onDestroy()
  }
}
