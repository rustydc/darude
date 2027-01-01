package io.darude.shelves;

import android.app.job.JobInfo;
import android.app.job.JobParameters;
import android.app.job.JobScheduler;
import android.app.job.JobService;
import android.content.ComponentName;
import android.content.Context;
import java.util.concurrent.Future;

public final class RefreshJob extends JobService {
    private static final int JOB_ID = 1;
    private static final long PERIOD_MS = 15 * 60 * 1000L;
    private Future<?> work;

    static void schedule(Context context) {
        JobScheduler scheduler = context.getSystemService(JobScheduler.class);
        if (!Shelves.signedIn(context)) {
            scheduler.cancel(JOB_ID);
            return;
        }
        JobInfo job = scheduler.getPendingJob(JOB_ID);
        if (job == null || job.getIntervalMillis() != PERIOD_MS) {
            scheduler.schedule(new JobInfo.Builder(JOB_ID, new ComponentName(context, RefreshJob.class))
                    .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                    .setPeriodic(PERIOD_MS).setPersisted(true).build());
        }
    }

    @Override public boolean onStartJob(JobParameters params) {
        work = Shelves.IO.submit(() -> {
            boolean synced = Shelves.refresh(this);
            if (!Thread.currentThread().isInterrupted()) jobFinished(params, !synced);
        });
        return true;
    }

    @Override public boolean onStopJob(JobParameters params) {
        if (work != null) work.cancel(true);
        return true;
    }
}
