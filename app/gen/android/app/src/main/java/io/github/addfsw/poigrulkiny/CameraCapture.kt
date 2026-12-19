package io.github.addfsw.poigrulkiny

import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.os.Build
import android.util.Log
import android.util.Range
import android.util.Size
import android.view.OrientationEventListener
import android.view.Surface
import androidx.annotation.OptIn
import androidx.camera.camera2.interop.Camera2Interop
import androidx.camera.camera2.interop.ExperimentalCamera2Interop
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.core.content.ContextCompat
import java.nio.ByteBuffer
import java.util.concurrent.Executors

/// Камера телефона для видео в комнате. Кадры (YUV 4:2:0, уже повёрнутые
/// как держат телефон) уходят в Rust (`app/src/android.rs`), там их сжимает
/// тот же кодер, что и на компьютере.
///
/// Камера привязана к жизни окна: свернули программу — CameraX сама
/// ставит камеру на паузу (у собеседников остаётся последний кадр), голос при
/// этом продолжает идти. Вернулись — камера снова снимает.
class CameraCapture(private val activity: MainActivity, private val onError: (Long) -> Unit) {
  private val executor = Executors.newSingleThreadExecutor()
  private var provider: ProcessCameraProvider? = null
  private var analysis: ImageAnalysis? = null
  private var clientToken = 0L
  private val directPlanes = arrayOfNulls<ByteBuffer>(3)
  @Volatile private var generation = 0L
  @Volatile private var running = false

  private val orientationListener = object : OrientationEventListener(activity.applicationContext) {
    override fun onOrientationChanged(orientation: Int) {
      if (orientation == ORIENTATION_UNKNOWN) return
      val rotation = when {
        orientation >= 315 || orientation < 45 -> Surface.ROTATION_0
        orientation < 135 -> Surface.ROTATION_270
        orientation < 225 -> Surface.ROTATION_180
        else -> Surface.ROTATION_90
      }
      analysis?.targetRotation = rotation
    }
  }

  /// Включить камеру: фронтальную или основную. Если такой нет — другую.
  fun start(front: Boolean, token: Long) {
    stop()
    clientToken = token
    val request = generation
    running = true
    try {
      val future = ProcessCameraProvider.getInstance(activity)
      future.addListener({
        if (!running || generation != request) return@addListener
        try {
          bind(future.get(), front, request)
        } catch (e: Throwable) {
          failed(request, e)
        }
      }, ContextCompat.getMainExecutor(activity))
    } catch (e: Throwable) {
      failed(request, e)
    }
  }

  private fun displayRotation(): Int =
    if (Build.VERSION.SDK_INT >= 30) {
      activity.display?.rotation ?: Surface.ROTATION_0
    } else {
      @Suppress("DEPRECATION")
      activity.windowManager.defaultDisplay.rotation
    }

  private fun pickFpsRange(front: Boolean): Range<Int>? {
    val wantedFacing = if (front) {
      CameraCharacteristics.LENS_FACING_FRONT
    } else {
      CameraCharacteristics.LENS_FACING_BACK
    }
    val manager = activity.getSystemService(CameraManager::class.java) ?: return null
    val preferred = Range(15, 30)
    return try {
      for (id in manager.cameraIdList) {
        val chars = manager.getCameraCharacteristics(id)
        if (chars.get(CameraCharacteristics.LENS_FACING) != wantedFacing) continue
        val ranges = chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES) ?: continue
        if (ranges.any { it == preferred }) return preferred
        val fit = ranges.filter { it.lower >= 15 && it.upper <= 30 }.maxByOrNull { it.upper }
        if (fit != null) return fit
      }
      null
    } catch (_: Exception) {
      null
    }
  }

  private fun ensureDirectAtZero(slot: Int, src: ByteBuffer): ByteBuffer {
    if (src.isDirect && src.position() == 0) return src
    if (src.isDirect) return src.slice()
    val needed = src.remaining()
    var dst = directPlanes[slot]
    if (dst == null || dst.capacity() < needed) {
      dst = ByteBuffer.allocateDirect(needed)
      directPlanes[slot] = dst
    }
    dst.clear()
    dst.put(src.duplicate())
    dst.flip()
    return dst
  }

  @OptIn(ExperimentalCamera2Interop::class)
  private fun bind(provider: ProcessCameraProvider, front: Boolean, request: Long) {
    val wanted = if (front) CameraSelector.DEFAULT_FRONT_CAMERA else CameraSelector.DEFAULT_BACK_CAMERA
    val other = if (front) CameraSelector.DEFAULT_BACK_CAMERA else CameraSelector.DEFAULT_FRONT_CAMERA
    val selector = when {
      provider.hasCamera(wanted) -> wanted
      provider.hasCamera(other) -> other
      else -> throw IllegalStateException("нет доступной камеры")
    }
    val useFront = selector == CameraSelector.DEFAULT_FRONT_CAMERA

    // 640×480 хватает на оба слоя телефона (180p и 360p); больше — только
    // лишняя работа на масштабирование.
    val resolution = ResolutionSelector.Builder()
      .setResolutionStrategy(
        ResolutionStrategy(
          Size(640, 480),
          ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER
        )
      )
      .build()
    val builder = ImageAnalysis.Builder()
      .setResolutionSelector(resolution)
      .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
      .setOutputImageFormat(ImageAnalysis.OUTPUT_IMAGE_FORMAT_YUV_420_888)
      .setOutputImageRotationEnabled(true)
      .setTargetRotation(displayRotation())
    pickFpsRange(useFront)?.let { fps ->
      Camera2Interop.Extender(builder)
        .setCaptureRequestOption(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, fps)
    }
    val analysis = builder.build()
    this.provider = provider
    this.analysis = analysis
    analysis.setAnalyzer(executor) { image ->
      try {
        if (running && generation == request) {
          val planes = image.planes
          if (planes.size >= 3 && planes[0].pixelStride == 1) {
            val y = ensureDirectAtZero(0, planes[0].buffer)
            val u = ensureDirectAtZero(1, planes[1].buffer)
            val v = ensureDirectAtZero(2, planes[2].buffer)
            nativeCameraFrame(
              image.width,
              image.height,
              y,
              planes[0].rowStride,
              u,
              v,
              planes[1].rowStride,
              planes[1].pixelStride
            )
          }
        }
      } catch (e: Throwable) {
        activity.runOnUiThread { failed(request, e) }
      } finally {
        image.close()
      }
    }
    provider.bindToLifecycle(activity, selector, analysis)
    if (orientationListener.canDetectOrientation()) {
      orientationListener.enable()
    }
  }

  private fun failed(request: Long, e: Throwable) {
    if (!running || generation != request) return
    Log.w("CameraCapture", "Не удалось включить камеру", e)
    stop()
    onError(clientToken)
  }

  fun stop() {
    generation++
    running = false
    orientationListener.disable()
    // Другой экземпляр Activity уже мог привязать свою камеру к тому же CameraProvider.
    val current = analysis
    val boundTo = provider
    analysis = null
    provider = null
    if (current != null) {
      try {
        current.clearAnalyzer()
        boundTo?.unbind(current)
      } catch (e: Exception) {
        Log.w("CameraCapture", "Не удалось освободить камеру", e)
      }
    }
  }

  fun release() {
    try {
      stop()
    } finally {
      directPlanes.fill(null)
      executor.shutdown()
    }
  }

  /// Кадр в Rust: плоскость яркости и плоскости U, V (у V тот же шаг, что у U).
  private external fun nativeCameraFrame(
    width: Int,
    height: Int,
    y: ByteBuffer,
    yStride: Int,
    u: ByteBuffer,
    v: ByteBuffer,
    uvStride: Int,
    uvPixelStride: Int
  )
}
