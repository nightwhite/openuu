package dev.openuu.app

import org.junit.Assert.assertEquals
import org.junit.Test

class FitRectTest {
    @Test
    fun aPictureWiderThanTheBoxIsFittedByItsWidth() {
        assertEquals(Placed(0, 687, 1000, 1312), fitRect(1000, 2000, 1600, 1000))
    }

    @Test
    fun aPictureTallerThanTheBoxIsFittedByItsHeight() {
        assertEquals(Placed(687, 0, 1312, 1000), fitRect(2000, 1000, 1000, 1600))
    }

    @Test
    fun aPictureOfTheBoxesShapeWiderThanTallIsFittedByWidth() {
        assertEquals(Placed(0, 750, 1000, 1250), fitRect(1000, 2000, 2000, 1000))
    }

    @Test
    fun aSmallPictureIsScaledUpToTheBox() {
        assertEquals(Placed(0, 250, 1000, 750), fitRect(1000, 1000, 100, 50))
    }
}
