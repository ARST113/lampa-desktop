package com.lampa.desktop

import java.io.File
import android.content.Context
import android.content.SharedPreferences
import android.graphics.Color
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.webkit.WebView
import android.widget.ArrayAdapter
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.OnBackPressedCallback
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.widget.addTextChangedListener
import androidx.lifecycle.Lifecycle
import com.google.android.material.button.MaterialButton
import com.google.android.material.card.MaterialCardView
import com.google.android.material.color.MaterialColors
import com.google.android.material.floatingactionbutton.FloatingActionButton
import com.google.android.material.textfield.TextInputLayout
import org.json.JSONArray
import org.json.JSONObject
import org.lampa.player.NativePlayer

class MainActivity : TauriActivity() {
  private var webView: WebView? = null
  private var lampaFab: FloatingActionButton? = null
  private var menuPanel: View? = null
  private var addressPanel: View? = null
  private var backDownTime = 0L
  private var hideFabRunnable: Runnable? = null
  private var cardsReady = false
  private val uiHandler = Handler(Looper.getMainLooper())
  private val historyPreferences by lazy {
    getSharedPreferences(HISTORY_PREFERENCES, Context.MODE_PRIVATE)
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    onBackPressedDispatcher.addCallback(
      this,
      object : OnBackPressedCallback(true) {
        override fun handleOnBackPressed() {
          handleBackPress()
        }
      },
    )
  }

  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    this.webView = webView
    cardsReady = false
    webView.post {
      if (lampaFab == null) installFab()
      showFab(blink = true)
    }
  }

  override fun onWebViewTitleChanged(webView: WebView, title: String) {
    if (title != CARDS_READY_TITLE || cardsReady) return
    cardsReady = true
    scheduleFabAutoHide()
  }

  override fun onWebViewPageStarted(webView: WebView, url: String) {
    cardsReady = false
    hideFabRunnable?.let(uiHandler::removeCallbacks)
    hideFabRunnable = null
  }

  override fun onResume() {
    super.onResume()
    NativePlayer.handshake(this)
  }

  override fun onPostResume() {
    super.onPostResume()
    if (menuPanel == null && addressPanel == null) restoreWebViewFocus()
    uiHandler.post { showFab(blink = true) }
  }

  override fun onPause() {
    dismissLampaMenu(restoreFocus = false)
    hideFab()
    super.onPause()
  }

  override fun onDestroy() {
    uiHandler.removeCallbacksAndMessages(null)
    menuPanel?.let { (it.parent as? ViewGroup)?.removeView(it) }
    menuPanel = null
    addressPanel?.let { (it.parent as? ViewGroup)?.removeView(it) }
    addressPanel = null
    lampaFab = null
    webView = null
    super.onDestroy()
  }

  override fun dispatchKeyEvent(event: KeyEvent): Boolean {
    when (event.keyCode) {
      KeyEvent.KEYCODE_MENU,
      KeyEvent.KEYCODE_TV_CONTENTS_MENU,
      KeyEvent.KEYCODE_TV_MEDIA_CONTEXT_MENU -> {
        if (event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0) showLampaMenu()
        return true
      }
      KeyEvent.KEYCODE_BACK -> {
        if (event.action == KeyEvent.ACTION_DOWN) {
          backDownTime = event.downTime
        } else if (event.action == KeyEvent.ACTION_UP) {
          handleBackPress()
        }
        return true
      }
    }
    return super.dispatchKeyEvent(event)
  }

  private fun handleBackPress() {
    if (addressPanel != null) {
      dismissAddressPanel()
      return
    }
    if (menuPanel != null) {
      dismissLampaMenu()
      return
    }
    val longPress = backDownTime != 0L &&
      android.os.SystemClock.uptimeMillis() - backDownTime >= ViewConfiguration.getLongPressTimeout()
    backDownTime = 0L
    if (longPress) {
      showLampaMenu()
    } else {
      val browser = webView
      if (browser?.canGoBack() == true) {
        browser.evaluateJavascript("window.history.back()", null)
      }
    }
  }

  private fun installFab() {
    val fab = FloatingActionButton(this).apply {
      id = View.generateViewId()
      size = FloatingActionButton.SIZE_MINI
      setImageResource(R.drawable.ic_lampa_menu)
      contentDescription = getString(R.string.lampa_change_address_description)
      visibility = View.GONE
      setOnClickListener { showAddressPanel() }
    }
    val margin = dp(16)
    val layoutParams = FrameLayout.LayoutParams(
      FrameLayout.LayoutParams.WRAP_CONTENT,
      FrameLayout.LayoutParams.WRAP_CONTENT,
      Gravity.BOTTOM or Gravity.START,
    ).apply { setMargins(margin, margin, margin, margin) }
    ViewCompat.setOnApplyWindowInsetsListener(fab) { view, insets ->
      val bars = insets.getInsets(
        WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout(),
      )
      val params = view.layoutParams as FrameLayout.LayoutParams
      params.setMargins(margin + bars.left, margin, margin + bars.right, margin + bars.bottom)
      view.layoutParams = params
      insets
    }
    addContentView(fab, layoutParams)
    fab.bringToFront()
    lampaFab = fab
  }

  private fun showFab(blink: Boolean = false) {
    val fab = lampaFab ?: return
    if (isFinishing || isDestroyed || !lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)) {
      return
    }
    fab.animate().cancel()
    fab.alpha = 1f
    fab.visibility = View.VISIBLE
    if (blink) {
      fab.animate()
        .alpha(0.2f)
        .setDuration(160)
        .withEndAction {
          if (!isDestroyed && fab.visibility == View.VISIBLE) {
            fab.animate().alpha(1f).setDuration(160).start()
          }
        }
        .start()
    }
    hideFabRunnable?.let(uiHandler::removeCallbacks)
    if (cardsReady) scheduleFabAutoHide()
  }

  private fun scheduleFabAutoHide() {
    val fab = lampaFab ?: return
    if (
      fab.visibility != View.VISIBLE ||
      menuPanel != null ||
      addressPanel != null ||
      isFinishing ||
      isDestroyed ||
      !lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)
    ) {
      return
    }
    hideFabRunnable?.let(uiHandler::removeCallbacks)
    val runnable = Runnable {
      hideFabRunnable = null
      hideFab()
    }
    hideFabRunnable = runnable
    uiHandler.postDelayed(runnable, FAB_AUTO_HIDE_MS)
  }

  private fun hideFab() {
    hideFabRunnable?.let(uiHandler::removeCallbacks)
    hideFabRunnable = null
    lampaFab?.animate()?.cancel()
    lampaFab?.alpha = 1f
    lampaFab?.visibility = View.GONE
  }

  private fun showLampaMenu() {
    if (isFinishing || isDestroyed || addressPanel != null) return
    dismissLampaMenu(restoreFocus = false)
    suspendWebViewFocus()
    val overlay = FrameLayout(this).apply {
      setBackgroundColor(Color.argb(150, 0, 0, 0))
      isClickable = true
      setOnClickListener { dismissLampaMenu() }
    }
    val card = MaterialCardView(this).apply {
      radius = dp(18).toFloat()
      cardElevation = dp(8).toFloat()
      setCardBackgroundColor(
        MaterialColors.getColor(this@MainActivity, com.google.android.material.R.attr.colorSurface, Color.WHITE),
      )
    }
    val item = TextView(this).apply {
      text = getString(R.string.lampa_change_address)
      textSize = 18f
      minHeight = dp(56)
      gravity = Gravity.CENTER_VERTICAL
      setPadding(dp(20), 0, dp(20), 0)
      setTextColor(
        MaterialColors.getColor(this@MainActivity, com.google.android.material.R.attr.colorOnSurface, Color.BLACK),
      )
      setOnClickListener { showAddressPanel() }
    }
    card.addView(
      item,
      FrameLayout.LayoutParams(
        FrameLayout.LayoutParams.MATCH_PARENT,
        FrameLayout.LayoutParams.WRAP_CONTENT,
      ),
    )
    overlay.addView(
      card,
      FrameLayout.LayoutParams(
        dp(240),
        FrameLayout.LayoutParams.WRAP_CONTENT,
        Gravity.BOTTOM or Gravity.END,
      ).apply { setMargins(dp(16), dp(16), dp(16), dp(88)) },
    )
    addContentView(
      overlay,
      FrameLayout.LayoutParams(
        FrameLayout.LayoutParams.MATCH_PARENT,
        FrameLayout.LayoutParams.MATCH_PARENT,
      ),
    )
    overlay.bringToFront()
    menuPanel = overlay
  }

  private fun dismissLampaMenu(restoreFocus: Boolean = true) {
    val panel = menuPanel ?: return
    menuPanel = null
    panel.setOnClickListener(null)
    (panel.parent as? ViewGroup)?.removeView(panel)
    if (restoreFocus && addressPanel == null) restoreWebViewFocus()
    if (addressPanel == null) showFab()
  }

  private fun showAddressPanel() {
    val browser = webView ?: return
    if (isFinishing || isDestroyed || addressPanel != null) return
    dismissLampaMenu(restoreFocus = false)
    hideFab()
    suspendWebViewFocus()
    val history = readAddressHistory()
    val overlay = FrameLayout(this).apply {
      setBackgroundColor(Color.argb(150, 0, 0, 0))
      isClickable = true
      setOnClickListener { hideKeyboard(it); dismissAddressPanel() }
    }
    val card = MaterialCardView(this).apply {
      radius = dp(18).toFloat()
      cardElevation = dp(8).toFloat()
      setCardBackgroundColor(
        MaterialColors.getColor(this@MainActivity, com.google.android.material.R.attr.colorSurface, Color.WHITE),
      )
      setContentPadding(dp(24), dp(20), dp(24), dp(16))
    }
    val scroll = ScrollView(this).apply { isFillViewport = true }
    val content = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
    val title = TextView(this).apply {
      text = getString(R.string.lampa_change_address)
      textSize = 20f
      setTextColor(
        MaterialColors.getColor(this@MainActivity, com.google.android.material.R.attr.colorOnSurface, Color.BLACK),
      )
    }
    val inputLayout = TextInputLayout(this).apply {
      boxBackgroundMode = TextInputLayout.BOX_BACKGROUND_OUTLINE
      hint = getString(R.string.lampa_address_hint)
      helperText = getString(R.string.lampa_address_helper)
    }
    val input = EditText(this).apply {
      id = View.generateViewId()
      setSingleLine()
      inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
      imeOptions = EditorInfo.IME_ACTION_DONE
      setText(readStoredLampaUrl() ?: browser.url.orEmpty())
      setSelection(text?.length ?: 0)
      addTextChangedListener {
        inputLayout.error = null
      }
    }
    val historyList = ListView(this).apply {
      visibility = View.GONE
      adapter = ArrayAdapter(this@MainActivity, android.R.layout.simple_list_item_1, history)
      setOnItemClickListener { _, _, position, _ ->
        (adapter.getItem(position) as? String)?.let { value ->
          input.setText(value)
          input.setSelection(value.length)
        }
        visibility = View.GONE
        inputLayout.error = null
      }
    }
    input.setOnClickListener {
      historyList.visibility = if (historyList.visibility == View.GONE) View.VISIBLE else View.GONE
    }
    inputLayout.addView(
      input,
      LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.MATCH_PARENT,
        LinearLayout.LayoutParams.WRAP_CONTENT,
      ),
    )
    val buttons = LinearLayout(this).apply {
      orientation = LinearLayout.HORIZONTAL
      gravity = Gravity.END
    }
    val cancel = MaterialButton(this).apply {
      text = getString(android.R.string.cancel)
      isAllCaps = false
      setOnClickListener { hideKeyboard(input); dismissAddressPanel() }
    }
    val load = MaterialButton(this).apply {
      text = getString(R.string.lampa_address_load)
      isAllCaps = false
    }
    val submitAddress = {
      val normalizedUrl = LampaUrl.normalize(input.text?.toString())
      if (normalizedUrl == null) {
        inputLayout.error = getString(R.string.lampa_address_invalid)
        input.requestFocus()
      } else {
        hideKeyboard(input)
        rememberAddress(normalizedUrl)
        cardsReady = false
        browser.evaluateJavascript(loadAddressScript(normalizedUrl)) {}
        dismissAddressPanel()
      }
    }
    load.setOnClickListener { submitAddress() }
    input.setOnEditorActionListener { _, actionId, _ ->
      if (actionId == EditorInfo.IME_ACTION_DONE) {
        submitAddress()
        true
      } else {
        false
      }
    }
    buttons.addView(
      cancel,
      LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.WRAP_CONTENT,
        LinearLayout.LayoutParams.WRAP_CONTENT,
      ),
    )
    buttons.addView(
      load,
      LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.WRAP_CONTENT,
        LinearLayout.LayoutParams.WRAP_CONTENT,
      ),
    )
    content.addView(
      title,
      LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.MATCH_PARENT,
        LinearLayout.LayoutParams.WRAP_CONTENT,
      ).apply { bottomMargin = dp(16) },
    )
    content.addView(
      inputLayout,
      LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.MATCH_PARENT,
        LinearLayout.LayoutParams.WRAP_CONTENT,
      ),
    )
    content.addView(
      historyList,
      LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.MATCH_PARENT,
        dp(160),
      ),
    )
    content.addView(
      buttons,
      LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.MATCH_PARENT,
        LinearLayout.LayoutParams.WRAP_CONTENT,
      ).apply { topMargin = dp(12) },
    )
    scroll.addView(
      content,
      ViewGroup.LayoutParams(
        ViewGroup.LayoutParams.MATCH_PARENT,
        ViewGroup.LayoutParams.WRAP_CONTENT,
      ),
    )
    card.addView(
      scroll,
      FrameLayout.LayoutParams(
        FrameLayout.LayoutParams.MATCH_PARENT,
        FrameLayout.LayoutParams.WRAP_CONTENT,
      ),
    )
    overlay.addView(
      card,
      FrameLayout.LayoutParams(
        FrameLayout.LayoutParams.MATCH_PARENT,
        FrameLayout.LayoutParams.WRAP_CONTENT,
        Gravity.CENTER,
      ).apply { setMargins(dp(24), dp(24), dp(24), dp(24)) },
    )
    ViewCompat.setOnApplyWindowInsetsListener(overlay) { _, insets ->
      val ime = insets.getInsets(WindowInsetsCompat.Type.ime())
      val bars = insets.getInsets(
        WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout(),
      )
      val params = card.layoutParams as FrameLayout.LayoutParams
      params.setMargins(
        dp(24),
        maxOf(dp(24), bars.top + dp(16)),
        dp(24),
        maxOf(dp(24), maxOf(bars.bottom, ime.bottom) + dp(16)),
      )
      card.layoutParams = params
      insets
    }
    addressPanel = overlay
    addContentView(
      overlay,
      FrameLayout.LayoutParams(
        FrameLayout.LayoutParams.MATCH_PARENT,
        FrameLayout.LayoutParams.MATCH_PARENT,
      ),
    )
    overlay.bringToFront()
    overlay.requestApplyInsets()
    input.post {
      if (addressPanel !== overlay || isFinishing || isDestroyed) return@post
      input.requestFocus()
      input.setSelection(input.text?.length ?: 0)
      val keyboard = getSystemService(INPUT_METHOD_SERVICE) as? InputMethodManager
      keyboard?.showSoftInput(input, InputMethodManager.SHOW_IMPLICIT)
    }
  }

  private fun dismissAddressPanel() {
    val panel = addressPanel ?: return
    addressPanel = null
    panel.setOnClickListener(null)
    (panel.parent as? ViewGroup)?.removeView(panel)
    restoreWebViewFocus()
    showFab()
  }

  private fun suspendWebViewFocus() {
    webView?.clearFocus()
    webView?.isFocusable = false
    webView?.isFocusableInTouchMode = false
  }

  private fun restoreWebViewFocus() {
    val browser = webView ?: return
    browser.isFocusable = true
    browser.isFocusableInTouchMode = true
    browser.post {
      if (!isDestroyed && addressPanel == null && menuPanel == null) browser.requestFocus()
    }
  }

  private fun hideKeyboard(view: View) {
    val keyboard = getSystemService(INPUT_METHOD_SERVICE) as? InputMethodManager
    keyboard?.hideSoftInputFromWindow(view.windowToken, 0)
  }

  private fun readStoredLampaUrl(): String? {
    val config = runCatching {
      JSONObject(File(applicationInfo.dataDir, "config.json").readText())
    }.getOrNull() ?: return null
    return config.optString("lampaUrl").let(LampaUrl::normalize)
  }

  private fun readAddressHistory(): List<String> {
    val stored = historyPreferences.getString(HISTORY_KEY, null) ?: return emptyList()
    return runCatching {
      val array = JSONArray(stored)
      (0 until array.length()).mapNotNull { index ->
        array.optString(index, null)?.let(LampaUrl::normalize)
      }
    }.getOrDefault(emptyList()).distinct().take(MAX_HISTORY)
  }

  private fun rememberAddress(url: String) {
    val history = (listOf(url) + readAddressHistory().filterNot { it == url }).take(MAX_HISTORY)
    historyPreferences.edit()
      .putString(HISTORY_KEY, JSONArray(history).toString())
      .apply()
  }

  private fun loadAddressScript(url: String): String =
    "if (window.electronAPI && window.electronAPI.loadUrl) {" +
      "Promise.resolve(window.electronAPI.loadUrl(${JSONObject.quote(url)})).catch(function () {});" +
      "}"

  private fun dp(value: Int): Int = (value * resources.displayMetrics.density).toInt()

  companion object {
    private const val HISTORY_PREFERENCES = "lampa_address_history"
    private const val HISTORY_KEY = "urls"
    private const val MAX_HISTORY = 10
    private const val CARDS_READY_TITLE = "__LAMPA_CARDS_READY__"
    private const val FAB_AUTO_HIDE_MS = 15_000L
  }
}
