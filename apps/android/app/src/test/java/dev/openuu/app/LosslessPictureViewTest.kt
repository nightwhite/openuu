package dev.openuu.app

import android.graphics.Bitmap
import org.junit.Assert.assertFalse
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment

@RunWith(RobolectricTestRunner::class)
class LosslessPictureViewTest {
    /** A view outside a window shows nothing: the picture is refused, so it goes back to the stream. */
    @Test
    fun aViewOutsideAWindowRefusesThePicture() {
        val view = LosslessPictureView(RuntimeEnvironment.getApplication()) { _, _ -> }
        val picture = LosslessShown(Bitmap.createBitmap(4, 2, Bitmap.Config.ARGB_8888), 0L) {}
        assertFalse(view.offer(picture))
    }
}
