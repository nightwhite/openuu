package dev.openuu.app

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.view.View

/** Where a picture sits in a box, in pixels: its left, top, right and bottom edges. */
internal data class Placed(val left: Int, val top: Int, val right: Int, val bottom: Int) {
    val width: Int get() = right - left
    val height: Int get() = bottom - top
}

/**
 * A picture of picWidth x picHeight in a box of boxWidth x boxHeight: as large as the box allows with its shape kept,
 * and centred. All sizes are positive.
 */
internal fun fitRect(boxWidth: Int, boxHeight: Int, picWidth: Int, picHeight: Int): Placed {
    val byWidth = boxWidth.toLong() * picHeight <= boxHeight.toLong() * picWidth
    val width = if (byWidth) boxWidth else (boxHeight.toLong() * picWidth / picHeight).toInt()
    val height = if (byWidth) (boxWidth.toLong() * picHeight / picWidth).toInt() else boxHeight
    val left = (boxWidth - width) / 2
    val top = (boxHeight - height) / 2
    return Placed(left, top, left + width, top + height)
}

/**
 * The lossless picture over the video of one stream, on the main thread. It shows a picture only while it is attached
 * and no video frame has been shown since the picture was made: an older picture is never drawn over a newer one.
 */
internal class LosslessPictureView(
    context: Context,
    private val onSize: (width: Int, height: Int) -> Unit,
) : View(context) {
    private var shown: LosslessShown? = null
    private var videoCount = 0L
    private var reported: Pair<Int, Int>? = null
    private val paint = Paint()
    private val destination = RectF()

    init {
        visibility = GONE
    }

    /** Takes [picture] when it is the newest there is. False, and nothing is shown, when it is not. */
    fun offer(picture: LosslessShown): Boolean {
        if (!isAttachedToWindow || picture.videoCount != videoCount) return false
        val previous = shown
        shown = picture
        visibility = VISIBLE
        previous?.release()
        reportSize(picture.bitmap.width, picture.bitmap.height)
        invalidate()
        return true
    }

    /** A video frame was shown: every picture held so far is older than it. */
    fun videoShown() {
        videoCount++
        hide()
    }

    /** Stops showing the picture and gives it back to the stream. */
    fun hide() {
        val previous = shown ?: return
        shown = null
        visibility = GONE
        previous.release()
        invalidate()
    }

    /** A new stream reports its picture size even when it is the size of the stream before. */
    fun forgetSize() {
        reported = null
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        OpenuuVideoRegistry.pictureAttachChanged(this)
    }

    override fun onDetachedFromWindow() {
        super.onDetachedFromWindow()
        hide()
        OpenuuVideoRegistry.pictureAttachChanged(this)
    }

    override fun onDraw(canvas: Canvas) {
        val bitmap = shown?.bitmap ?: return
        val at = fitRect(width, height, bitmap.width, bitmap.height)
        // Drawn at its own size the pixels are copied as they are; scaled, the picture is filtered.
        paint.isFilterBitmap = at.width != bitmap.width || at.height != bitmap.height
        destination.set(at.left.toFloat(), at.top.toFloat(), at.right.toFloat(), at.bottom.toFloat())
        canvas.drawBitmap(bitmap, null, destination, paint)
    }

    private fun reportSize(pictureWidth: Int, pictureHeight: Int) {
        val size = pictureWidth to pictureHeight
        if (size == reported) return
        reported = size
        onSize(pictureWidth, pictureHeight)
    }
}
