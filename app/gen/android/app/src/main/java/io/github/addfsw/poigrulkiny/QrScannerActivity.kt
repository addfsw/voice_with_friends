package io.github.addfsw.poigrulkiny

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.os.Bundle
import android.os.SystemClock
import android.util.Size
import android.view.Gravity
import android.view.View
import android.widget.Button
import android.widget.FrameLayout
import android.widget.TextView
import androidx.activity.enableEdgeToEdge
import androidx.appcompat.app.AppCompatActivity
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import com.google.zxing.BinaryBitmap
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/// Офлайн-сканер QR-кодов (CameraX + ZXing core) для подключения к каналу
/// или переноса профиля на второе устройство.
class QrScannerActivity : AppCompatActivity() {
  companion object {
    const val EXTRA_QR_TEXT = "qr_text"
    private const val CAMERA_REQ = 77
    private const val ANALYZE_INTERVAL_MS = 100L
  }

  private lateinit var previewView: PreviewView
  private val executor = Executors.newSingleThreadExecutor()
  private val done = AtomicBoolean(false)
  private var cameraProvider: ProcessCameraProvider? = null
  private var preview: Preview? = null
  private var analysis: ImageAnalysis? = null
  private var yBytes = ByteArray(0)
  private var lastAnalyzeMs = 0L

  private fun dp(value: Int): Int = (value * resources.displayMetrics.density + 0.5f).toInt()
  private fun dpf(value: Float): Float = value * resources.displayMetrics.density

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)

    val container = FrameLayout(this).apply {
      setBackgroundColor(Color.BLACK)
    }
    previewView = PreviewView(this)
    container.addView(previewView)

    val frameSize = dp(240)
    val frame = View(this).apply {
      background = GradientDrawable().apply {
        setColor(Color.TRANSPARENT)
        setStroke(dp(2), Color.rgb(124, 108, 255))
        cornerRadius = dpf(16f)
      }
      layoutParams = FrameLayout.LayoutParams(frameSize, frameSize, Gravity.CENTER)
    }
    container.addView(frame)

    val hintPadH = dp(16)
    val hintBaseTop = dp(32)
    val hintBaseBottom = dp(12)
    val hint = TextView(this).apply {
      text = "Наведите камеру на QR-код"
      setTextColor(Color.WHITE)
      textSize = 16f
      gravity = Gravity.CENTER
      setPadding(hintPadH, hintBaseTop, hintPadH, hintBaseBottom)
      layoutParams = FrameLayout.LayoutParams(
        FrameLayout.LayoutParams.MATCH_PARENT,
        FrameLayout.LayoutParams.WRAP_CONTENT,
        Gravity.TOP
      )
    }
    container.addView(hint)

    val cancelBottomBase = dp(32)
    val cancelParams = FrameLayout.LayoutParams(
      dp(168),
      dp(48),
      Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL
    ).apply {
      bottomMargin = cancelBottomBase
    }
    val cancel = Button(this).apply {
      text = "Отмена"
      setTextColor(Color.WHITE)
      isAllCaps = false
      background = GradientDrawable().apply {
        setColor(Color.argb(180, 30, 32, 40))
        cornerRadius = dpf(14f)
      }
      layoutParams = cancelParams
      setOnClickListener { finish() }
    }
    container.addView(cancel)

    ViewCompat.setOnApplyWindowInsetsListener(container) { _, insets ->
      val bars = insets.getInsets(
        WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout()
      )
      hint.setPadding(hintPadH + bars.left, hintBaseTop + bars.top, hintPadH + bars.right, hintBaseBottom)
      cancelParams.bottomMargin = cancelBottomBase + bars.bottom
      cancel.layoutParams = cancelParams
      insets
    }

    setContentView(container)
    ViewCompat.requestApplyInsets(container)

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
      if (isFinishing || isDestroyed) return@addListener
      val provider = try {
        future.get()
      } catch (_: Exception) {
        finish()
        return@addListener
      }

      val selector = when {
        provider.hasCamera(CameraSelector.DEFAULT_BACK_CAMERA) -> CameraSelector.DEFAULT_BACK_CAMERA
        provider.hasCamera(CameraSelector.DEFAULT_FRONT_CAMERA) -> CameraSelector.DEFAULT_FRONT_CAMERA
        else -> {
          finish()
          return@addListener
        }
      }

      releaseCamera()

      val newPreview = Preview.Builder().build().also {
        it.setSurfaceProvider(previewView.surfaceProvider)
      }

      val resolution = ResolutionSelector.Builder()
        .setResolutionStrategy(
          ResolutionStrategy(
            Size(1280, 720),
            ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER
          )
        )
        .build()

      val reader = QRCodeReader()
      val newAnalysis = ImageAnalysis.Builder()
        .setResolutionSelector(resolution)
        .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
        .build()

      newAnalysis.setAnalyzer(executor) { image ->
        try {
          if (done.get()) return@setAnalyzer
          val now = SystemClock.elapsedRealtime()
          if (now - lastAnalyzeMs < ANALYZE_INTERVAL_MS) return@setAnalyzer
          lastAnalyzeMs = now

          val plane = image.planes[0]
          val buffer = plane.buffer
          val rowStride = plane.rowStride
          val imgW = image.width
          val imgH = image.height
          val needed = buffer.remaining()
          if (rowStride <= 0 || imgW <= 0 || imgH <= 0 || needed < imgW) return@setAnalyzer

          val cropW = (imgW * 6 / 10).coerceIn(1, imgW)
          val cropH = (imgH * 6 / 10).coerceIn(1, imgH)
          val left = (imgW - cropW) / 2
          val top = (imgH - cropH) / 2
          val lastOffset = (top + cropH - 1).toLong() * rowStride + left + cropW
          if (lastOffset > needed) return@setAnalyzer

          if (yBytes.size < needed) {
            yBytes = ByteArray(needed)
          }
          try {
            buffer.get(yBytes, 0, needed)
            buffer.rewind()
          } catch (_: Exception) {
            return@setAnalyzer
          }

          val source = PlanarYUVLuminanceSource(
            yBytes,
            rowStride,
            imgH,
            left,
            top,
            cropW,
            cropH,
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
              if (!isFinishing && !isDestroyed) {
                setResult(RESULT_OK, Intent().putExtra(EXTRA_QR_TEXT, text))
                finish()
              }
            }
          }
        } finally {
          image.close()
        }
      }

      try {
        cameraProvider = provider
        preview = newPreview
        analysis = newAnalysis
        provider.bindToLifecycle(this, selector, newPreview, newAnalysis)
      } catch (_: Exception) {
        releaseCamera()
        finish()
      }
    }, ContextCompat.getMainExecutor(this))
  }

  private fun releaseCamera() {
    val p = cameraProvider
    val prev = preview
    val anal = analysis
    cameraProvider = null
    preview = null
    analysis = null
    try {
      anal?.clearAnalyzer()
    } catch (_: Exception) {}
    if (p != null) {
      val useCases = listOfNotNull(prev, anal).toTypedArray()
      if (useCases.isNotEmpty()) {
        try {
          p.unbind(*useCases)
        } catch (_: Exception) {}
      }
    }
  }

  override fun onDestroy() {
    done.set(true)
    releaseCamera()
    executor.shutdown()
    super.onDestroy()
  }
}
