package io.darude.shelves;

import android.app.job.JobInfo;
import android.app.job.JobParameters;
import android.app.job.JobScheduler;
import android.app.job.JobService;
import android.content.ComponentName;
import android.content.Context;
import java.util.concurrent.Future;

public final class RefreshJob extends JobService {
    private Future<?> work;

    static void schedule(Context context) {
        JobScheduler scheduler = context.getSystemService(JobScheduler.class);
        if (Shelves.ids(context).isEmpty()) {
            scheduler.cancel(1);
        } else if (scheduler.getPendingJob(1) == null) {
            scheduler.schedule(new JobInfo.Builder(1, new ComponentName(context, RefreshJob.class))
                    .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                    .setPeriodic(30 * 60 * 1000L).setPersisted(true).build());
        }
    }

    @Override public boolean onStartJob(JobParameters params) {
        work = Shelves.IO.submit(() -> {
            for (String id : Shelves.ids(this)) {
                if (Thread.currentThread().isInterrupted()) return;
                Shelves.refresh(this, id);
            }
            if (!Thread.currentThread().isInterrupted()) jobFinished(params, false);
        });
        return true;
    }

    @Override public boolean onStopJob(JobParameters params) {
        if (work != null) work.cancel(true);
        return true;
    }
}
