package com.x1f4r.legion

import android.app.UiModeManager
import android.content.Context
import android.content.res.Configuration
import android.os.Build
import androidx.appcompat.app.AppCompatDelegate

/**
 * The theme chosen in Appearance, kept on the native side as well, so that the splash screen and
 * the empty window before the page are already drawn in it.
 */
internal object AppTheme {
  const val SYSTEM = "system"
  private const val DARK = "dark"
  private const val LIGHT = "light"
  private const val PREFS = "appearance"
  private const val KEY = "theme"

  private fun stored(context: Context): String =
    context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getString(KEY, SYSTEM) ?: SYSTEM

  /** Android 12 and newer keep the choice themselves. Android 11 is told on each start. */
  fun restore(context: Context) {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) return
    AppCompatDelegate.setDefaultNightMode(
      when (stored(context)) {
        DARK -> AppCompatDelegate.MODE_NIGHT_YES
        LIGHT -> AppCompatDelegate.MODE_NIGHT_NO
        else -> AppCompatDelegate.MODE_NIGHT_FOLLOW_SYSTEM
      },
    )
  }

  fun set(context: Context, theme: String) {
    if (theme != SYSTEM && theme != DARK && theme != LIGHT) return
    if (theme == stored(context)) return
    context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().putString(KEY, theme).apply()
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) {
      restore(context)
      return
    }
    context.getSystemService(UiModeManager::class.java)?.setApplicationNightMode(
      when (theme) {
        DARK -> UiModeManager.MODE_NIGHT_YES
        LIGHT -> UiModeManager.MODE_NIGHT_NO
        else -> UiModeManager.MODE_NIGHT_AUTO
      },
    )
  }

  fun isDark(context: Context, config: Configuration): Boolean =
    when (stored(context)) {
      DARK -> true
      LIGHT -> false
      else ->
        (config.uiMode and Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES
    }

  fun background(context: Context, dark: Boolean): Int {
    val config = Configuration(context.resources.configuration)
    config.uiMode = (config.uiMode and Configuration.UI_MODE_NIGHT_MASK.inv()) or
      if (dark) Configuration.UI_MODE_NIGHT_YES else Configuration.UI_MODE_NIGHT_NO
    return context.createConfigurationContext(config).getColor(R.color.legion_bg)
  }
}
