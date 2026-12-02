package org.lampa.player

class LampaPlayerActivity : PlayerActivity() {
    override fun isLampaSession(): Boolean = true

    override fun finish() {
        super.finish()
        overridePendingTransition(0, 0)
    }
}
