/* SPDX-License-Identifier: MIT */
/* SPDX-FileCopyrightText: 2026 Alexander Wagner */
/* Prints the ABI facts the Rust side asserts against. Compiled twice: once by
 * build.rs for the vendored libsrt, once by CI against a system libsrt. */
#include <stddef.h>
#include <stdio.h>
#include "srt.h"

#define F(f) printf("off %-28s %4zu size %2zu\n", #f, offsetof(struct CBytePerfMon, f), sizeof(((struct CBytePerfMon*)0)->f))

int main(void)
{
    printf("sizeof CBytePerfMon %zu\n", sizeof(struct CBytePerfMon));
    printf("sizeof SRT_TRACEBSTATS %zu\n", sizeof(SRT_TRACEBSTATS));
    printf("sizeof SRT_SOCKSTATUS %zu\n", sizeof(SRT_SOCKSTATUS));
    printf("sizeof SRTSOCKET %zu\n", sizeof(SRTSOCKET));
    printf("sizeof SRT_SOCKOPT %zu\n", sizeof(SRT_SOCKOPT));
    printf("sizeof SRT_MSGCTRL %zu\n", sizeof(SRT_MSGCTRL));
    printf("sizeof SRT_KM_STATE %zu\n", sizeof(enum SRT_KM_STATE));
    printf("version %x\n", (unsigned)SRT_VERSION_VALUE);
    F(msTimeStamp);
    F(pktSentTotal);
    F(pktRecvTotal);
    F(pktSndLossTotal);
    F(pktRcvLossTotal);
    F(pktRetransTotal);
    F(pktRcvDropTotal);
    F(byteRecvTotal);
    F(byteRcvLossTotal);
    F(byteRcvDropTotal);
    F(pktRcvRetrans);
    F(pktReorderDistance);
    F(msRTT);
    F(mbpsBandwidth);
    F(mbpsRecvRate);
    F(msRcvBuf);
    F(msRcvTsbPdDelay);
    F(pktRcvBuf);
    F(byteRcvBuf);
    F(pktRecvUniqueTotal);
    F(byteRecvUniqueTotal);
    F(pktRcvDrop);
    F(byteRcvDrop);
    return 0;
}
