package dev.openuu.app

import android.view.View.MeasureSpec
import org.junit.Assert.assertEquals
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.webrtc.RendererCommon
import org.webrtc.SurfaceViewRenderer

/** The UI places clicks on the picture by fitting its size into the box, so the renderer has to do the same. */
@RunWith(RobolectricTestRunner::class)
class LetterboxLayoutTest {
    private lateinit var renderer: SurfaceViewRenderer
    private lateinit var box: LetterboxLayout

    @Before
    fun setUp() {
        val context = RuntimeEnvironment.getApplication()
        renderer = SurfaceViewRenderer(context).apply { setScalingType(RendererCommon.ScalingType.SCALE_ASPECT_FIT) }
        box = LetterboxLayout(context, renderer)
    }

    /** The box always gets an exact size, as NSH gives one to a component. */
    private fun layOut(width: Int, height: Int): List<Int> {
        box.measure(
            MeasureSpec.makeMeasureSpec(width, MeasureSpec.EXACTLY),
            MeasureSpec.makeMeasureSpec(height, MeasureSpec.EXACTLY),
        )
        box.layout(0, 0, width, height)
        return listOf(renderer.left, renderer.top, renderer.right, renderer.bottom)
    }

    @Test
    fun aWidePictureInATallBoxGetsBarsAboveAndBelow() {
        renderer.onFrameResolutionChanged(1600, 1000, 0)
        assertEquals(listOf(0, 687, 1000, 1312), layOut(1000, 2000))
    }

    @Test
    fun aTallPictureInAWideBoxGetsBarsAtTheSides() {
        renderer.onFrameResolutionChanged(1000, 1600, 0)
        assertEquals(listOf(687, 0, 1312, 1000), layOut(2000, 1000))
    }

    @Test
    fun theRendererFollowsAPictureThatChangesShape() {
        renderer.onFrameResolutionChanged(1600, 1000, 0)
        layOut(1000, 2000)
        renderer.onFrameResolutionChanged(2000, 1000, 0)
        assertEquals(listOf(0, 750, 1000, 1250), layOut(1000, 2000))
    }
}
